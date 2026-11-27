"""Cache admission after real Requests streaming/decoding, without network."""
from dataclasses import replace
from io import BytesIO
import gzip

import pytest
import requests
from urllib3.response import HTTPResponse

from tofu_search.config import SearchConfig, bind_call_config
from tofu_search.fetch import core, http, utils

pytestmark = pytest.mark.unit

URL = 'https://integrity.example/article.json'
BODY = b'{"content":"Synthetic public response with sufficient text for cache testing."}'


@pytest.fixture
def source(monkeypatch):
    sends = []
    state = {'body': BODY, 'headers': {}}

    def transport(_adapter, _wire_send, request, **_kwargs):
        sends.append(request.url)
        headers = {'Content-Type': 'application/json', 'Cache-Control': 'public',
                   **state['headers']}
        response = requests.Response()
        response.request, response.url, response.status_code = request, request.url, 200
        response.headers.update(headers)
        if state.get('prebuffered'):
            response._content = state['body']
            response._content_consumed = True
        else:
            # The normal Requests iterator calls urllib3.raw.stream with
            # decode_content=True. The fake has no socket or external server.
            response.raw = HTTPResponse(
                body=BytesIO(state['body']), headers=headers, preload_content=False,
                enforce_content_length=state.get('enforce_length', False))
        return response

    config = SearchConfig(requests_transport=transport, block_private_addresses=False,
                          proxy_url='', proxy_dual_attempt=False)
    monkeypatch.setattr(core, '_fetch_cache', utils._FetchCache())
    monkeypatch.setattr(http, '_fetch_cache', core._fetch_cache)
    monkeypatch.setattr(core, '_html_head_cache', utils._FetchCache())
    monkeypatch.setattr(core, '_get_reader', lambda _url: None)
    monkeypatch.setattr(core, '_try_browser_fetch', lambda *_a, **_kw: None)
    monkeypatch.setattr(core, '_try_playwright_fallback', lambda *_a, **_kw: None)

    def read(cfg=None):
        diag = {}
        with bind_call_config(cfg or config):
            return core.fetch_page_content(URL, max_chars=1000, diag=diag), diag

    return state, sends, read, config


@pytest.mark.parametrize('delta', [-7, 7])
def test_mismatched_identity_length_is_readable_but_not_cached(source, delta):
    state, sends, read, _ = source
    # A host adapter may return already-consumed bytes, independent of socket
    # framing. Both shorter and longer than the declared size must be misses.
    state.update(prebuffered=True, headers={'Content-Length': str(len(BODY) + delta)})
    first, _ = read()
    second, _ = read()
    assert first == second == BODY.decode()
    assert sends == [URL, URL]


def test_public_gzip_wire_length_differs_from_decoded_length_but_is_cacheable(source):
    state, sends, read, _ = source
    encoded = gzip.compress(BODY, mtime=0)
    assert len(encoded) != len(BODY)
    state.update(body=encoded, headers={'Content-Encoding': 'gzip',
                                        'Content-Length': str(len(encoded))})
    first, _ = read()
    second, _ = read()
    assert first == second == BODY.decode()
    assert sends == [URL], 'a valid compressed public response must still hit'


def test_incomplete_gzip_stream_is_readable_but_not_cached(source):
    state, sends, read, _ = source
    # A complete HTTP body may itself contain an unfinished compressed stream;
    # urllib3 can yield the decoded text without noticing its missing trailer.
    encoded = gzip.compress(BODY, mtime=0)[:-8]
    state.update(body=encoded, headers={'Content-Encoding': 'gzip',
                                        'Content-Length': str(len(encoded))})
    first, _ = read()
    second, _ = read()
    assert first == second == BODY.decode()
    assert sends == [URL, URL]


def test_predecoded_compressed_body_without_wire_proof_is_not_cached(source):
    state, sends, read, _ = source
    state.update(prebuffered=True, headers={'Content-Encoding': 'gzip',
                                             'Content-Length': str(len(BODY))})
    first, _ = read()
    second, _ = read()
    assert first == second == BODY.decode()
    assert sends == [URL, URL]


def test_complete_public_identity_is_cached_and_rule_change_rechecked(source):
    state, sends, read, config = source
    state['headers'] = {'Content-Length': str(len(BODY))}
    assert read()[0] == BODY.decode()
    assert read()[0] == BODY.decode()
    assert sends == [URL]
    result, diag = read(replace(config, skip_domains={'integrity.example'}))
    assert result is None and diag['reason'] == 'skip_domain'
    assert sends == [URL]


def test_close_delimited_response_is_readable_but_not_reused(source):
    state, sends, read, _ = source
    state['headers'] = {}  # Neither Content-Length nor a chunked terminator.
    assert read()[0] == BODY.decode()
    assert read()[0] == BODY.decode()
    assert sends == [URL, URL]


def test_zero_length_header_with_nonempty_body_does_not_certify(source):
    state, sends, read, _ = source
    state.update(prebuffered=True, headers={'Content-Length': '0'})
    assert read()[0] == BODY.decode()
    assert read()[0] == BODY.decode()
    assert sends == [URL, URL]


def test_conflicting_transfer_and_length_do_not_certify(source):
    state, sends, read, _ = source
    state.update(prebuffered=True, headers={'Content-Length': str(len(BODY)),
                                           'Transfer-Encoding': 'chunked'})
    assert read()[0] == BODY.decode()
    assert read()[0] == BODY.decode()
    assert sends == [URL, URL]


def test_unproven_content_encoding_is_readable_but_not_reused(source):
    state, sends, read, _ = source
    state.update(prebuffered=True, headers={'Content-Encoding': 'opaque-coding',
                                           'Content-Length': str(len(BODY))})
    assert read()[0] == BODY.decode()
    assert read()[0] == BODY.decode()
    assert sends == [URL, URL]


@pytest.mark.parametrize('delta', [-7, 7])
def test_gzip_length_mismatch_is_not_cached(source, delta):
    state, sends, read, _ = source
    encoded = gzip.compress(BODY, mtime=0)
    state.update(body=encoded, headers={'Content-Encoding': 'gzip',
                                        'Content-Length': str(len(encoded) + delta)})
    assert read()[0] == BODY.decode()
    assert read()[0] == BODY.decode()
    assert sends == [URL, URL]


def test_empty_response_remains_empty_and_is_not_reused(source):
    state, sends, read, _ = source
    state.update(body=b'', headers={'Content-Length': '0'})
    assert read()[0] is None
    assert read()[0] is None
    assert sends == [URL, URL]


def test_gzip_206_head_compares_range_with_encoded_bytes(source):
    state, sends, _read, config = source
    url = 'https://integrity.example/date'
    decoded = b'<meta property="article:published_time" content="2024-04-03T01:02:03Z">'
    encoded = gzip.compress(decoded, mtime=0)
    assert len(encoded) != len(decoded)

    def transport(_adapter, _wire_send, request, **_kwargs):
        sends.append(request.url)
        headers = {'Content-Type': 'text/html', 'Cache-Control': 'public',
                   'Content-Encoding': 'gzip', 'Content-Length': str(len(encoded)),
                   'Content-Range': f'bytes 0-{len(encoded) - 1}/{len(encoded) + 20}'}
        response = requests.Response()
        response.request, response.url, response.status_code = request, request.url, 206
        response.headers.update(headers)
        response.raw = HTTPResponse(body=BytesIO(encoded), headers=headers, preload_content=False)
        return response

    with bind_call_config(replace(config, requests_transport=transport)):
        assert core.get_publish_date_from_url(url) == '2024-04-03'
        assert core.get_publish_date_from_url(url) == '2024-04-03'
    assert sends == [url]


@pytest.mark.parametrize('final_chunk', [b'0\r\n\r\n', b'0\r\n'])
def test_chunked_terminator_not_proven_by_urllib3_does_not_cache(source, final_chunk):
    """Requests accepts an EOF where the trailer terminator should be."""
    import http.client

    _state, sends, read, config = source
    headers = {'Content-Type': 'application/json', 'Cache-Control': 'public',
               'Transfer-Encoding': 'chunked'}
    wire = (b'HTTP/1.1 200 OK\r\nContent-Type: application/json\r\n'
            b'Cache-Control: public\r\nTransfer-Encoding: chunked\r\n\r\n'
            + f'{len(BODY):x}\r\n'.encode() + BODY + b'\r\n' + final_chunk)

    class SyntheticSocket:
        def makefile(self, *_args, **_kwargs):
            return BytesIO(wire)

    def transport(_adapter, _wire_send, request, **_kwargs):
        sends.append(request.url)
        framed = http.client.HTTPResponse(SyntheticSocket(), method='GET')
        framed.begin()
        response = requests.Response()
        response.request, response.url, response.status_code = request, request.url, 200
        response.headers.update(headers)
        response.raw = HTTPResponse(body=framed, headers=headers, preload_content=False,
                                    original_response=framed)
        return response

    cfg = replace(config, requests_transport=transport)
    assert read(cfg)[0] == BODY.decode()
    assert read(cfg)[0] == BODY.decode()
    assert sends == [URL, URL]


@pytest.mark.parametrize('raw_deflate', [False, True])
def test_complete_deflate_representation_can_be_reused(source, raw_deflate):
    import zlib

    state, sends, read, _ = source
    compressor = zlib.compressobj(wbits=-zlib.MAX_WBITS if raw_deflate else zlib.MAX_WBITS)
    encoded = compressor.compress(BODY) + compressor.flush()
    state.update(body=encoded, headers={'Content-Encoding': 'deflate',
                                        'Content-Length': str(len(encoded))})
    assert read()[0] == BODY.decode()
    assert read()[0] == BODY.decode()
    assert sends == [URL]


def test_unfinished_deflate_representation_is_not_reused(source):
    import zlib

    state, sends, read, _ = source
    encoded = zlib.compress(BODY)[:-4]
    state.update(body=encoded, headers={'Content-Encoding': 'deflate',
                                        'Content-Length': str(len(encoded))})
    assert read()[0] == BODY.decode()
    assert read()[0] == BODY.decode()
    assert sends == [URL, URL]


def test_partially_consumed_200_head_is_not_promoted_to_a_cache_entry(source):
    _state, sends, _read, config = source
    url = 'https://integrity.example/long-date'
    body = (b'<meta property="article:published_time" content="2024-04-03T01:02:03Z">'
            + b' ' * 25000)

    def transport(_adapter, _wire_send, request, **_kwargs):
        sends.append(request.url)
        headers = {'Content-Type': 'text/html', 'Cache-Control': 'public',
                   'Content-Length': str(len(body))}
        response = requests.Response()
        response.request, response.url, response.status_code = request, request.url, 200
        response.headers.update(headers)
        response.raw = HTTPResponse(body=BytesIO(body), headers=headers, preload_content=False)
        return response

    with bind_call_config(replace(config, requests_transport=transport)):
        assert core.get_publish_date_from_url(url) == '2024-04-03'
        assert core.get_publish_date_from_url(url) == '2024-04-03'
    assert sends == [url, url]


def test_preconsumed_gzip_stream_cannot_certify_partial_decoded_text(source):
    _state, sends, read, config = source
    encoded = gzip.compress(BODY, mtime=0)
    headers = {'Content-Type': 'application/json', 'Cache-Control': 'public',
               'Content-Encoding': 'gzip', 'Content-Length': str(len(encoded))}

    def transport(_adapter, _wire_send, request, **_kwargs):
        sends.append(request.url)
        response = requests.Response()
        response.request, response.url, response.status_code = request, request.url, 200
        response.headers.update(headers)
        response.raw = HTTPResponse(body=BytesIO(encoded), headers=headers, preload_content=False)
        assert response.raw.read(10, decode_content=True) == BODY[:10]
        return response

    cfg = replace(config, requests_transport=transport)
    assert read(cfg)[0] == BODY[10:].decode()
    assert read(cfg)[0] == BODY[10:].decode()
    assert sends == [URL, URL]


def test_gzip_unknown_initial_wire_position_cannot_be_certified(source):
    _state, sends, read, config = source
    encoded = gzip.compress(BODY, mtime=0)
    headers = {'Content-Type': 'application/json', 'Cache-Control': 'public',
               'Content-Encoding': 'gzip', 'Content-Length': str(len(encoded))}

    def transport(_adapter, _wire_send, request, **_kwargs):
        sends.append(request.url)
        response = requests.Response()
        response.request, response.url, response.status_code = request, request.url, 200
        response.headers.update(headers)
        response.raw = HTTPResponse(body=BytesIO(encoded), headers=headers, preload_content=False)
        def unknown_position():
            raise OSError('synthetic raw position unavailable')
        response.raw.tell = unknown_position
        return response

    cfg = replace(config, requests_transport=transport)
    assert read(cfg)[0] == BODY.decode()
    assert read(cfg)[0] == BODY.decode()
    assert sends == [URL, URL]


def test_standard_urllib3_incomplete_length_does_not_publish_success(source):
    state, sends, read, _ = source
    state.update(body=BODY, enforce_length=True,
                 headers={'Content-Length': str(len(BODY) + 20)})
    assert read()[0] is None
    assert read()[0] is None
    assert sends == [URL, URL]
