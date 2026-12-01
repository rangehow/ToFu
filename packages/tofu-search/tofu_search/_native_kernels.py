"""Native text and structured-retrieval kernels routed to the Rust engine.

When ``tofu_search._native`` (PyO3 extension built with ``--features python``)
is installed on a supported interpreter, calls run in-process. Otherwise all
structured/provider kernels delegate directly to the standalone pure-Rust
``tofu-search-cli`` binary via :mod:`tofu_search._rust_bridge` — zero
duplicated pure-Python parsers.
"""

from __future__ import annotations

import importlib
import logging
import sys

from tofu_search._rust_bridge import bridge as _rb

_log = logging.getLogger('tofu_search.native_kernels')
_native_path = None


def supports_python(version_info) -> bool:
    version = tuple(version_info[:3])
    return (3, 12, 13) <= version < (3, 13)


if supports_python(sys.version_info):
    try:
        native = importlib.import_module('tofu_search._native')
    except ModuleNotFoundError as error:
        if error.name != 'tofu_search._native':
            raise
        native = None
        reason = 'extension-absent'
    else:
        _native_path = getattr(native, '__file__', None)
        reason = 'loaded'
else:
    native = None
    reason = 'unsupported-interpreter'

_log.info('[NativeKernels] backend=%s reason=%s interpreter=%s extension=%s',
          'native' if native is not None else 'python',
          reason, sys.version.split()[0], _native_path)


def _rs_html_fragment_to_text(html: str) -> str:
    return _rb.call('extract-html', {
        'action': 'html_fragment_to_text',
        'html': html or '',
    })


def _rs_reconstruct_openalex_abstract(json_text: str) -> str:
    return _rb.call('parse-vertical', {
        'kind': 'openalex_abstract',
        'body': json_text or '',
    })


def _rs_parse_openalex_works(json_text: str, max_results: int = 15) -> list[dict]:
    return _rb.call('parse-vertical', {
        'kind': 'openalex',
        'body': json_text or '',
        'max_results': int(max_results),
    })


def _rs_format_openalex_work(json_text: str) -> str | None:
    return _rb.call('parse-vertical', {
        'kind': 'openalex_format',
        'body': json_text or '',
    })


def _rs_parse_rss_feed(xml_text: str, default_source: str = 'RSS',
                       max_results: int = 10) -> list[dict]:
    return _rb.call('parse-vertical', {
        'kind': 'rss',
        'body': xml_text or '',
        'default_source': default_source or 'RSS',
        'max_results': int(max_results),
    })


def _rs_format_wikipedia_extract(json_text: str, url: str = '') -> str | None:
    return _rb.call('parse-vertical', {
        'kind': 'wikipedia',
        'body': json_text or '',
        'url': url or '',
    })


def _rs_format_stackexchange_qa(question_json: str, answers_json: str = '') -> str | None:
    return _rb.call('parse-vertical', {
        'kind': 'stackexchange_qa',
        'body': question_json or '',
        'answers_json': answers_json or '',
    })


def _rs_format_hn_thread(item_json: str, comments_json: list[str] | None = None) -> str | None:
    return _rb.call('parse-vertical', {
        'kind': 'hn',
        'body': item_json or '',
        'comments_json': list(comments_json or ()),
    })


def _rs_format_github_item(item_json: str, comments_json: str = '',
                           kind: str = 'issue') -> str | None:
    return _rb.call('parse-vertical', {
        'kind': 'github_item',
        'body': item_json or '',
        'comments_json': comments_json or '',
        'item_kind': kind or 'issue',
    })


def _rs_build_provider_request(provider: str, query: str, max_results: int = 6,
                               freshness: str = '', full_content: bool = False,
                               api_key: str = '') -> dict:
    return _rb.call('parse-provider', {
        'action': 'request',
        'provider': provider or '',
        'query': query or '',
        'max_results': int(max_results or 6),
        'freshness': freshness or '',
        'full_content': bool(full_content),
        'api_key': api_key or '',
    })


def _rs_parse_provider_response(provider: str, body_json: str,
                                max_results: int = 6) -> list[dict]:
    return _rb.call('parse-provider', {
        'action': 'parse',
        'provider': provider or '',
        'body': body_json or '',
        'max_results': int(max_results),
    })


PYTHON_STRUCTURED_KERNELS = {
    'html_fragment_to_text': _rs_html_fragment_to_text,
    'reconstruct_openalex_abstract': _rs_reconstruct_openalex_abstract,
    'parse_openalex_works': _rs_parse_openalex_works,
    'format_openalex_work': _rs_format_openalex_work,
    'parse_rss_feed': _rs_parse_rss_feed,
    'format_wikipedia_extract': _rs_format_wikipedia_extract,
    'format_stackexchange_qa': _rs_format_stackexchange_qa,
    'format_hn_thread': _rs_format_hn_thread,
    'format_github_item': _rs_format_github_item,
    'build_provider_request': _rs_build_provider_request,
    'parse_provider_response': _rs_parse_provider_response,
}


def _select(name: str):
    fn = getattr(native, name, None) if native is not None else None
    return fn if fn is not None else PYTHON_STRUCTURED_KERNELS[name]


html_fragment_to_text = _select('html_fragment_to_text')
reconstruct_openalex_abstract = _select('reconstruct_openalex_abstract')
parse_openalex_works = _select('parse_openalex_works')
format_openalex_work = _select('format_openalex_work')
parse_rss_feed = _select('parse_rss_feed')
format_wikipedia_extract = _select('format_wikipedia_extract')
format_stackexchange_qa = _select('format_stackexchange_qa')
format_hn_thread = _select('format_hn_thread')
format_github_item = _select('format_github_item')
build_provider_request = _select('build_provider_request')
parse_provider_response = _select('parse_provider_response')
