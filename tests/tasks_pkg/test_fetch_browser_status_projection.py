"""Streaming fetch keeps an unknown browser status visible per item."""
import pytest

pytestmark = pytest.mark.unit

URL = 'https://reference.example/browser-document'


def test_streaming_single_preserves_unknown_status_marker(monkeypatch):
    from lib.tasks_pkg.streaming_tool_executor import StreamingToolAccumulator
    from lib.tasks_pkg.handlers.search import _core

    item = {
        'url': URL, 'page_content': 'Usable browser document content.',
        'is_pdf': False, 'raw_chars': 38, 'filtered_chars': 38,
        'error_msg': None, 'saved_path': None, 'is_asset': False,
        'reason': 'extracted_ok', 'browser_status_unknown': True,
    }
    monkeypatch.setattr(_core, '_fetch_url_one', lambda *a, **k: item)
    accumulator = StreamingToolAccumulator(
        {'id': 'stream-status', 'aborted': False, 'lastUserQuery': 'read it'},
        project_path='/tmp')
    try:
        result = accumulator._execute_one('fetch_url', {'url': URL})
    finally:
        accumulator.close(wait=True)
    assert 'Usable browser document content.' in str(result)
    assert 'HTTP status unknown' in str(result)
    assert result.result_producer_metadata == {'browserHttpStatusUnknown': True}


def test_paper_batch_keeps_unknown_status(monkeypatch):
    from tests.tasks_pkg.test_fetch_batch_demand import _execute

    sibling = 'https://reference.example/sibling.json'
    items = {
        URL: {
            'url': URL, 'page_content': 'Usable browser document content.',
            'is_pdf': False, 'raw_chars': 38, 'filtered_chars': 38,
            'error_msg': None, 'saved_path': None, 'is_asset': False,
            'reason': 'extracted_ok', 'browser_status_unknown': True,
        },
        sibling: {
            'url': sibling, 'page_content': '{"sibling":"OK"}',
            'is_pdf': False, 'raw_chars': 16, 'filtered_chars': 16,
            'error_msg': None, 'saved_path': None, 'is_asset': False,
            'reason': 'extracted_ok', 'browser_status_unknown': False,
        },
    }
    text, rows = _execute(
        monkeypatch, 'paper', lambda url, *a, **k: items[url],
        [{'url': URL}, {'url': sibling}])
    assert 'HTTP status unknown' in text
    assert '{"sibling":"OK"}' in text
    assert [row['url'] for row in rows] == [URL, sibling]


def test_streaming_batch_keeps_unknown_and_sibling(monkeypatch):
    from lib.tasks_pkg.streaming_tool_executor import StreamingToolAccumulator
    from lib.tasks_pkg.handlers.search import _core

    sibling = 'https://reference.example/sibling.json'
    items = {
        URL: {
            'url': URL, 'page_content': 'Usable browser document content.',
            'is_pdf': False, 'raw_chars': 38, 'filtered_chars': 38,
            'error_msg': None, 'saved_path': None, 'is_asset': False,
            'reason': 'extracted_ok', 'browser_status_unknown': True,
        },
        sibling: {
            'url': sibling, 'page_content': '{"sibling":"OK"}',
            'is_pdf': False, 'raw_chars': 16, 'filtered_chars': 16,
            'error_msg': None, 'saved_path': None, 'is_asset': False,
            'reason': 'extracted_ok', 'browser_status_unknown': False,
        },
    }
    monkeypatch.setattr(_core, '_fetch_url_one', lambda url, *a, **k: items[url])
    accumulator = StreamingToolAccumulator(
        {'id': 'stream-batch-status', 'aborted': False, 'lastUserQuery': 'read it'},
        project_path='/tmp')
    try:
        result = accumulator._execute_one(
            'fetch_url', {'urls': [{'url': URL}, {'url': sibling}]})
    finally:
        accumulator.close(wait=True)
    text = str(result)
    assert 'Usable browser document content.' in text
    assert 'HTTP status unknown' in text
    assert '{"sibling":"OK"}' in text
    assert result.result_producer_metadata == {'browserHttpStatusUnknown': True}
