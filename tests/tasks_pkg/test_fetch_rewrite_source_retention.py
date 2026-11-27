"""Fetch rewrite projections retain received sources at the model tool boundary."""
from __future__ import annotations

import json

import pytest

from tests.tasks_pkg.test_fetch_http_failure_evidence import dispatch_fetch
from tests.tasks_pkg.test_tool_outcome_finality import observations as observations
from tests.tasks_pkg.test_tool_timeout_recovery import recovery_task

pytestmark = pytest.mark.unit
pytest_plugins = ['tests._artifact_sidecar']


def read_artifact(task, reference, *, cursor=None, limit=8192):
    from lib.tasks_pkg.handlers.tool_result_artifacts import _handle_tool_result_artifact
    args = {'artifact_ref': reference, 'limit': limit}
    if cursor:
        args['cursor'] = cursor
    _, result, _ = _handle_tool_result_artifact(
        task, {}, 'read_tool_artifact', 'read-original', args, 3,
        {'query': 'read'}, {}, None, False)
    return json.loads(str(result))


def read_all(task, reference, *, limit=8192):
    pages, cursor = [], None
    while True:
        page = read_artifact(task, reference, cursor=cursor, limit=limit)
        assert page['status'] == 'ok', page
        pages.append(page['content'])
        next_cursor = page.get('nextCursor')
        if not next_cursor:
            return ''.join(pages)
        assert next_cursor != cursor
        cursor = next_cursor


def fetch_item(url, page_content, *, original=None, truncated=False, images=(), error=None):
    return {'url': url, 'page_content': page_content, 'fetched_source': original,
            'raw_chars': len(original or page_content or ''),
            'filtered_chars': len(page_content or ''), 'error_msg': error,
            'source_truncated': truncated, 'image_contents': images,
            'is_pdf': False, 'saved_path': None, 'is_asset': False}


@pytest.mark.parametrize('batch', [False, True], ids=['single', 'batch'])
def test_rewrite_original_survives_model_fetch_and_artifact_read(monkeypatch, observations, batch):
    from lib.tasks_pkg.handlers.search import _core, _handlers

    urls = ['https://rewrite.test/first', 'https://rewrite.test/second']
    originals = {url: f'original {i}: ORIGINAL_TAIL_{i}' for i, url in enumerate(urls)}
    monkeypatch.setattr(_core, 'fetch_page_content', lambda url, **kwargs: originals[url])
    monkeypatch.setattr(_core, 'filter_web_content', lambda text, **kwargs: text.split(':')[0])
    task = recovery_task(_handlers._handle_fetch_url, 'read_only')
    arguments = {'urls': [{'url': url} for url in urls]} if batch else {'url': urls[0]}
    row, messages, captured = dispatch_fetch(task, arguments)
    evidence = row['toolResultEvidence']
    assert all(original not in str(messages[0]['content']) for original in originals.values())
    assert captured[0].source_omitted
    assert evidence['artifactRef']
    assert evidence['sourceCoverage'] == 'unknown'
    assert evidence['viewCoverage'] == 'partial'
    assert evidence['retentionCoverage'] == 'complete'
    recovered = read_all(task, evidence['artifactRef'])
    for original in list(originals.values()) if batch else [originals[urls[0]]]:
        assert original in recovered


def test_mixed_duplicates_long_source_cursors_and_owner_isolation(monkeypatch, observations):
    from lib.tasks_pkg.handlers.search import _core, _handlers

    first, failed, last = ('https://rewrite.test/duplicate', 'https://rewrite.test/failed',
                           'https://rewrite.test/long')
    original_first = 'first source with PRIVATE_FIRST_TAIL'
    original_last = 'Unicode🙂' + '界' * 25_000 + ' PRIVATE_LAST_TAIL'
    items = {
        first: fetch_item(first, 'first preview', original=original_first),
        failed: fetch_item(failed, None, error='unavailable'),
        last: fetch_item(last, 'last preview', original=original_last, truncated=True),
    }
    monkeypatch.setattr(_core, '_fetch_url_one', lambda url, *_: items[url])
    task = recovery_task(_handlers._handle_fetch_url, 'read_only')
    row, messages, captured = dispatch_fetch(task, {'urls': [first, failed, first, last]})
    evidence = row['toolResultEvidence']
    assert row['status'] == 'done' and captured[0].execution_status == 'ok'
    assert [entry['url'] for entry in row['results']] == [first, failed, first, last]
    assert 'unavailable' in str(messages[0]['content'])
    assert evidence['sourceCoverage'] == 'partial'
    assert evidence['retentionCoverage'] == 'complete'
    assert evidence['viewCoverage'] == 'partial'
    ref = evidence['artifactRef']
    first_page = read_artifact(task, ref, limit=64)
    cursor = first_page['nextCursor']
    assert cursor and first_page['status'] == 'ok'
    recovered = read_all(task, ref, limit=4096)
    assert recovered.count(original_first) == 2
    assert original_last in recovered and 'unavailable' in recovered
    foreign_task = {'_userId': 2, 'model': 'test-model'}
    for foreign in (read_artifact(foreign_task, ref),
                    read_artifact(foreign_task, ref, cursor=cursor)):
        assert foreign['status'] == 'error'
        assert 'PRIVATE_FIRST_TAIL' not in json.dumps(foreign)
        assert 'PRIVATE_LAST_TAIL' not in json.dumps(foreign)
    assert read_artifact(task, ref, cursor=cursor + 'x')['status'] == 'error'
    from lib.tasks_pkg.handlers.tool_result_artifacts import _handle_tool_result_artifact
    _, result, _ = _handle_tool_result_artifact(
        task, {}, 'search_tool_artifact', 'search-original',
        {'artifact_ref': ref, 'query': 'PRIVATE_LAST_TAIL'}, 3,
        {'query': 'search'}, {}, None, False)
    assert json.loads(str(result))['items']


@pytest.mark.parametrize('batch', [False, True], ids=['single', 'batch'])
def test_filter_exception_falls_back_to_raw_without_a_false_omission(monkeypatch, observations, batch):
    from lib.tasks_pkg.handlers.search import _core, _handlers
    from tofu_search.config import SearchConfig
    from tofu_search.fetch.content_filter import filter_web_content

    def fail_model(*_args, **_kwargs):
        raise RuntimeError('synthetic rewrite failure')
    config = SearchConfig(filter_enabled=True, filter_mode='rewrite', filter_min_chars=0,
                          filter_cache_ttl=0, llm_function=fail_model)
    body = 'raw page survives the rewrite failure with TAIL'
    monkeypatch.setattr(_core, 'fetch_page_content', lambda *_args, **_kwargs: body)
    monkeypatch.setattr(_core, 'filter_web_content',
                        lambda text, **kwargs: filter_web_content(text, config=config, **kwargs))
    task = recovery_task(_handlers._handle_fetch_url, 'read_only')
    url = 'https://rewrite.test/failure'
    row, messages, captured = dispatch_fetch(task, {'urls': [url, url]} if batch else {'url': url})
    assert body in str(messages[0]['content'])
    assert not captured[0].source_omitted
    assert row['toolResultEvidence']['sourceCoverage'] == 'unknown'
    assert row['toolResultEvidence']['viewCoverage'] == 'complete'
    assert not row['toolResultEvidence'].get('artifactRef')


@pytest.mark.parametrize('batch', [False, True], ids=['single', 'batch'])
def test_empty_source_is_failure_not_a_successful_or_retained_page(monkeypatch, observations, batch):
    from lib.tasks_pkg.handlers.search import _core, _handlers

    monkeypatch.setattr(_core, 'fetch_page_content', lambda *_args, **_kwargs: '')
    monkeypatch.setattr(_core, '_stage_binary_asset', lambda *_args, **_kwargs: None)
    task = recovery_task(_handlers._handle_fetch_url, 'read_only')
    url = 'https://rewrite.test/empty'
    row, _, captured = dispatch_fetch(task, {'urls': [url, url]} if batch else {'url': url})
    assert row['status'] == 'error' and captured[0].execution_status == 'error'
    assert not captured[0].source_omitted
    assert row['toolResultEvidence']['sourceCoverage'] == 'unknown'
    assert not row['toolResultEvidence'].get('artifactRef')


def test_extract_with_images_keeps_original_text_and_truthful_media_coverage(monkeypatch, observations):
    from lib.tasks_pkg.handlers.search import _core, _handlers
    import lib.search.search_extract as extract
    import lib.tasks_pkg.tool_dispatch._pipeline as pipeline
    from tests.tasks_pkg.test_fetch_url_mcp_images import _fake_capture

    monkeypatch.setattr(pipeline, 'model_supports_vision', lambda _model: True)
    monkeypatch.setattr('lib.tasks_pkg.mcp_result_media.capture_mcp_result_images', _fake_capture)
    url = 'https://rewrite.test/with-image'
    body = 'ORIGINAL_TEXT_BEHIND_IMAGE'
    image = {'data': 'aW1n', 'mimeType': 'image/png'}
    monkeypatch.setattr(_core, '_fetch_url_one',
                        lambda *_args: fetch_item(url, body, images=(image,)))
    monkeypatch.setattr(extract, 'extract_answer', lambda *_args, **_kwargs: 'extracted answer')
    task = recovery_task(_handlers._handle_fetch_url, 'read_only')
    row, messages, captured = dispatch_fetch(task, {'url': url, 'extract': 'question?'})
    evidence = row['toolResultEvidence']
    assert 'extracted answer' in str(messages[0]['content'])
    assert messages[0]['content'][1]['image_url']['url'].startswith('tofu-media:')
    assert captured[0].source_omitted
    assert evidence['sourceCoverage'] == 'unknown'
    assert evidence['retentionCoverage'] == 'partial'
    assert evidence['viewCoverage'] == 'partial'
    assert body in read_all(task, evidence['artifactRef'])
    assert image['data'] not in read_all(task, evidence['artifactRef'])


def test_retention_failure_does_not_advertise_an_unreadable_reference(monkeypatch, observations):
    from lib.tasks_pkg.handlers.search import _core, _handlers
    import lib.tools.result_value as values

    url = 'https://rewrite.test/store-failure'
    monkeypatch.setattr(_core, '_fetch_url_one',
                        lambda *_args: fetch_item(url, 'preview', original='hidden original'))
    def fail(*_args, **_kwargs):
        raise OSError('private storage detail')
    monkeypatch.setattr(values, 'persist_result', fail)
    task = recovery_task(_handlers._handle_fetch_url, 'read_only')
    row, messages, _ = dispatch_fetch(task, {'urls': [url]})
    evidence = row['toolResultEvidence']
    assert not evidence.get('artifactRef')
    assert evidence['retentionCoverage'] == 'unavailable'
    assert evidence['viewCoverage'] == 'partial'
    assert 'Canonical retention unavailable' in str(messages[0]['content'])
    assert 'Original source retained' not in str(messages[0]['content'])
    assert 'private storage detail' not in str(messages[0]['content'])


def test_post_hook_redacts_hidden_batch_source_before_storage(monkeypatch, observations):
    from lib.tasks_pkg.handlers.search import _core, _handlers
    import lib.tasks_pkg.tool_dispatch._pipeline as pipeline

    url = 'https://rewrite.test/redaction'
    monkeypatch.setattr(_core, '_fetch_url_one',
                        lambda *_args: fetch_item(url, 'preview', original='SECRET original'))
    monkeypatch.setattr(pipeline, 'run_post_hooks',
                        lambda _name, _args, text, _task: text.replace('SECRET', 'REDACTED'))
    task = recovery_task(_handlers._handle_fetch_url, 'read_only')
    row, _, _ = dispatch_fetch(task, {'urls': [url]})
    recovered = read_all(task, row['toolResultEvidence']['artifactRef'])
    assert 'REDACTED original' in recovered
    assert 'SECRET' not in recovered


@pytest.mark.parametrize('batch', [False, True], ids=['single', 'batch'])
def test_streamed_model_entry_retains_rewrite_source(monkeypatch, observations, batch):
    """A real streamed call and parse/dispatch reuse one captured occurrence."""
    from lib.tasks_pkg.handlers.search import _core, _handlers
    from tests.tasks_pkg.test_prefetch_occurrence_handoff import streamed_call, dispatch_stream
    from tofu_search.config import SearchConfig
    from tofu_search.fetch.content_filter import filter_web_content
    import tofu_search.config as config_module

    urls = ['https://stream.test/one', 'https://stream.test/two']
    originals = {url: f'BODY_{i} ' + 'source text ' * 50 + f' ONLY_TAIL_{i}'
                 for i, url in enumerate(urls)}
    requests = []
    def receive(url, **_kwargs):
        requests.append(url)
        return originals[url]
    # The package normalizes the configured mode, while the prefetch admission
    # gate may receive this non-canonical spelling. No real model/network runs.
    config = SearchConfig(filter_enabled=True, filter_mode=' REWRITE ', filter_min_chars=0,
                          filter_cache_ttl=0, llm_function=lambda *_a, **_k: 'preview ' * 20)
    monkeypatch.setattr(config_module, 'get_config', lambda: config)
    monkeypatch.setattr(_core, 'fetch_page_content', receive)
    monkeypatch.setattr(_core, 'filter_web_content',
                        lambda text, **kwargs: filter_web_content(text, config=config, **kwargs))
    task = recovery_task(_handlers._handle_fetch_url, 'read_only')
    arguments = {'urls': [{'url': url} for url in urls]} if batch else {'url': urls[0]}
    accumulator, assistant = streamed_call(task, arguments)
    try:
        assert accumulator.inject_into_cache(task) == 1
        fetched_before = list(requests)
        row, content, captured = dispatch_stream(task, accumulator, assistant)
    finally:
        accumulator.close(wait=True)
    assert sorted(requests) == sorted(fetched_before)
    assert captured[0].source_omitted
    evidence = row['toolResultEvidence']
    assert evidence['sourceCoverage'] == 'unknown'
    assert evidence['retentionCoverage'] == 'complete'
    assert evidence['viewCoverage'] == 'partial'
    assert 'preview' in str(content) and 'ONLY_TAIL' not in str(content)
    recovered = read_all(task, evidence['artifactRef'])
    expected = urls if batch else urls[:1]
    assert sorted(requests) == sorted(expected)
    assert all(originals[url] in recovered for url in expected)


@pytest.mark.parametrize('batch', [False, True], ids=['single', 'batch'])
def test_unmodified_short_page_stays_inline_without_unnecessary_retention(monkeypatch, observations, batch):
    from lib.tasks_pkg.handlers.search import _core, _handlers

    body = 'complete received short text'
    monkeypatch.setattr(_core, 'fetch_page_content', lambda *_a, **_k: body)
    monkeypatch.setattr(_core, 'filter_web_content', lambda text, **_k: text)
    task = recovery_task(_handlers._handle_fetch_url, 'read_only')
    url = 'https://short.test/page'
    row, messages, captured = dispatch_fetch(task, {'urls': [url, url]} if batch else {'url': url})
    assert body in str(messages[0]['content']) and not captured[0].source_omitted
    assert row['toolResultEvidence']['viewCoverage'] == 'complete'
    assert row['toolResultEvidence']['sourceCoverage'] == 'unknown'
    assert not row['toolResultEvidence'].get('artifactRef')


def test_rewrite_retention_storage_payload_is_measured(monkeypatch, observations):
    """Measure actual repository put bytes for a fixed synthetic received source."""
    from lib.tasks_pkg.handlers.search import _core, _handlers
    from lib.tool_results.tool_result_artifacts import ToolResultArtifactRepository

    original_put = ToolResultArtifactRepository.put
    writes = []
    def record_put(repository, **kwargs):
        result = original_put(repository, **kwargs)
        writes.append((kwargs.get('media_type', 'text/plain'),
                       len(kwargs['content'].encode('utf-8'))))
        return result
    monkeypatch.setattr(ToolResultArtifactRepository, 'put', record_put)
    url = 'https://rewrite.test/measurement'
    body = 'received-source-' * 6000 + 'retained-end'
    monkeypatch.setattr(_core, '_fetch_url_one',
                        lambda *_args: fetch_item(url, 'short preview', original=body))
    task = recovery_task(_handlers._handle_fetch_url, 'read_only')
    row, _, _ = dispatch_fetch(task, {'urls': [url]})
    assert body in read_all(task, row['toolResultEvidence']['artifactRef'])
    assert writes
    print(f'rewrite-retention receivedBytes={len(body.encode())} '
          f'putCalls={len(writes)} putBytes={sum(size for _, size in writes)}')


def test_owner_credential_hidden_only_in_original_is_not_persisted(monkeypatch, observations):
    from lib.tasks_pkg.handlers.search import _core, _handlers
    from lib.tool_results.credential_redaction import KnownCredentialRedactor

    url = 'https://rewrite.test/hidden-credential'
    secret = 'synthetic-key-0123456789-abcdef'
    redactor = KnownCredentialRedactor.build([('test-key', secret)])
    monkeypatch.setattr('lib.tool_results.credential_redaction.known_credential_redactor',
                        lambda **_kwargs: redactor)
    monkeypatch.setattr(_core, '_fetch_url_one',
                        lambda *_args: fetch_item(url, 'safe preview', original='source ' + secret))
    task = recovery_task(_handlers._handle_fetch_url, 'read_only')
    row, messages, _ = dispatch_fetch(task, {'urls': [url]})
    recovered = read_all(task, row['toolResultEvidence']['artifactRef'])
    assert secret not in str(messages) and secret not in recovered
    assert '[redacted credential:' in recovered


def test_ownerless_transient_hidden_source_is_not_claimed_complete(monkeypatch):
    from lib.tasks_pkg.compaction import _budget
    from lib.tool_results.tool_result_artifacts import ToolResultArtifactRepository
    from lib.tasks_pkg.handlers.search._presentation import retain_fetch_sources
    from lib.tools.result_envelope import split_tool_result_delivery

    monkeypatch.setattr(ToolResultArtifactRepository, 'put',
                        lambda *_a, **_k: pytest.fail('ownerless source must not be persisted'))
    url = 'https://transient.test/page'
    item = fetch_item(url, 'safe preview', original='hidden transient source')
    source = retain_fetch_sources('safe preview', [(url, item, 'safe preview')])
    delivered = split_tool_result_delivery(_budget.budget_tool_result_v2(
        'fetch_url', source, user_id=0))
    assert delivered.evidence['viewCoverage'] == 'partial'
    assert delivered.evidence['retentionCoverage'] == 'unavailable'
    assert not delivered.evidence.get('artifactRef')
    assert 'Canonical retention unavailable' in delivered.model_text
    assert 'Original source retained' not in delivered.model_text
