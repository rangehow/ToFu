"""The conversation's user language reaches search engines as request context.

The engine never translates the query; it only uses the language for its
market/UI-language parameters. Verify both hops: handler → _web_search_one →
the per-call SearchConfig bound for the engine workers.
"""

from types import SimpleNamespace

import pytest

from lib.tasks_pkg.handlers.search import _core, _handlers

pytestmark = pytest.mark.unit

QUERY = 'wxclawbot-cli GitHub WeChat ClawBot'


def test_web_search_one_binds_the_user_language_for_the_engine_call(monkeypatch):
    captured = {}

    def fake_perform(query, **kwargs):
        captured['query'] = query
        captured['config'] = kwargs.get('config')
        return []

    monkeypatch.setattr(_core, 'perform_web_search', fake_perform)
    _core._web_search_one(QUERY, '', vertical='off', ui_language='ja')

    assert captured['query'] == QUERY
    assert captured['config'].search_language == 'ja'


def test_web_search_handler_forwards_the_conversation_ui_language(monkeypatch):
    calls = []

    def one(query, user_question, freshness, vertical='auto', ui_language=''):
        calls.append((query, ui_language))
        results = []
        return results, None, None, None

    formatter = lambda *args, **kwargs: 'formatted'
    monkeypatch.setattr(_handlers, '_load_search_backend',
                        lambda: (SimpleNamespace(_web_search_one=one), formatter))
    monkeypatch.setattr(_handlers, 'append_event', lambda task, event: None)

    task = {'id': 'lang', '_userId': 17, 'lastUserQuery': 'topic', 'aborted': False}
    _handlers._handle_web_search(
        task, {}, 'web_search', 'call', {'query': QUERY}, 1, {},
        {'uiLang': 'ja'}, '/tmp', False)

    assert calls == [(QUERY, 'ja')]
