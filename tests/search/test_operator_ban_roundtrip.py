"""Real Settings API and tool share operator bans, not optimizer fetch skips."""
import json

import pytest

pytestmark = pytest.mark.api


def test_settings_api_and_update_tool_roundtrip_preserve_rule_scope(
        flask_client, tmp_path, monkeypatch):
    import lib
    import lib.search.search_settings as settings
    import lib.tasks_pkg.handlers.search._settings as handler
    import routes.config as route
    from lib.search.saved_domain_lists import saved_skip_domains

    path = tmp_path / 'server_config.json'
    path.write_text(json.dumps({'search': {'fetch_skip_domains': ['optimizer.example']}}))
    monkeypatch.setattr(route, '_SERVER_CONFIG_PATH', str(path))
    monkeypatch.setattr(settings, '_CONFIG_FILE', str(path))
    monkeypatch.setattr(settings, 'audit_log', lambda *_a, **_k: None)
    monkeypatch.setattr(handler, '_finalize_tool_round', lambda *_a, **_k: None)
    # Keep all reload state in this test process and restore it at teardown; the
    # Settings route and tool both still perform their real persisted writes.
    def reload_scratch():
        data = json.loads(path.read_text())
        monkeypatch.setattr(lib, 'SKIP_DOMAINS', saved_skip_domains(data.get('search')))
    monkeypatch.setattr(lib, 'reload_config', reload_scratch)

    saved_rule = 'www.Example.test:8443/Private'
    response = flask_client.post('/api/v4/server-config',
                                 json={'search': {'skip_domains': [saved_rule]}})
    assert response.status_code == 200, response.get_data(as_text=True)
    added = ['www.Another.test:8080/Private', 'localhost:8080/private',
             '*/**/secret', '[2001:db8::1]:443/Private']
    _id, text, _ = handler._handle_update_search_settings(
        {}, None, 'update_search_settings', 'tc1', {'block_domain': added}, 1,
        {'query': 'update_search_settings'}, {}, None, False)
    assert 'Rejected:' not in text
    payload = flask_client.get('/api/v4/server-config').get_json()
    search = payload.get('data', payload)['search']
    assert set(search['skip_domains']) == set([saved_rule, *added])
    assert set(settings.apply_updates({})['effective']['skip_domains']) == set([saved_rule, *added])
    assert json.loads(path.read_text())['search']['fetch_skip_domains'] == ['optimizer.example']
    _id, text, _ = handler._handle_update_search_settings(
        {}, None, 'update_search_settings', 'tc2', {'unblock_domain': added[0]}, 2,
        {'query': 'update_search_settings'}, {}, None, False)
    assert 'Rejected:' not in text
    payload = flask_client.get('/api/v4/server-config').get_json()
    assert set(payload.get('data', payload)['search']['skip_domains']) == set([saved_rule, *added[1:]])
