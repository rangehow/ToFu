"""HTML content, metadata, fragment, and code-blob extraction routed to Rust."""

from __future__ import annotations

import functools
import importlib
import threading

import trafilatura
from trafilatura.deduplication import LRUCache
from trafilatura.settings import LRU_SIZE

from tofu_search._rust_bridge import bridge as _rb
from tofu_search.fetch.html_fragments import fragment_identifier, select_fragment_html
from tofu_search.fetch.html_rendering import javascript_notice, rendering_signals
from tofu_search.fetch.html_streaming import restore_completed_streams
from tofu_search.fetch.utils import _get_bs4
from tofu_search.log import get_logger

logger = get_logger(__name__)
_native = importlib.import_module('tofu_search._native_kernels').native
_TRAFILATURA_LOCK = threading.Lock()

__all__ = ['extract_html_publish_date', 'extract_links_from_soup', 'extract_html_text']


def extract_html_publish_date(html):
    if not html:
        return ''
    if isinstance(html, bytes):
        html = html.decode('utf-8', errors='replace')
    elif not isinstance(html, str):
        html = str(html)
    return _rb.call('extract-html', {'action': 'extract_publish_date', 'html': html[:50_000]})


def extract_links_from_soup(soup, base_url=''):
    return _rb.call('fetch_ops', {
        'action': 'extract_links_from_html',
        'html': str(soup),
        'base_url': str(base_url or ''),
    })


def _try_extract_github_blob(html_text, url=''):
    return _rb.call('extract-html', {'action': 'extract_github_blob', 'html': html_text or ''})


def _try_extract_code_blob(html_text, url):
    if not url:
        return None
    return _rb.call('extract-html', {'action': 'extract_code_blob', 'html': html_text or '', 'url': str(url)})


def _prepare_article_tree(html):
    prepped = _rb.call('fetch_ops', {'action': 'prepare_article_html', 'html': html if isinstance(html, str) else ''})
    return trafilatura.load_html(prepped) if prepped else None


def _sanitized_soup(html, *, rendering=None):
    soup = _get_bs4()(html, 'html.parser')
    requires_javascript = javascript_notice(soup) if rendering is not None else False
    for tag in ('script', 'style', 'nav', 'header', 'footer', 'aside', 'iframe',
                'noscript', 'form', 'svg', 'input', 'select', 'textarea'):
        for el in soup.find_all(tag):
            el.decompose()
    for el in soup.find_all(lambda e: (
        e.get('hidden') is not None
        or str(e.get('aria-hidden', '')).strip().lower() == 'true'
        or 'display' in str(e.get('style', '')).lower() and 'none' in str(e.get('style', '')).lower()
    )):
        el.decompose()
    if rendering is not None:
        rendering.update(rendering_signals(soup, requires_javascript=requires_javascript))
    return soup


def extract_html_text(html, max_chars, url='', *, scope=None):
    if scope is not None:
        for k in ('fragment', 'document_text', 'rendering'):
            scope.pop(k, None)
    code = _try_extract_code_blob(html, url)
    if code:
        return code[:max_chars] + '\n[…truncated]' if (max_chars and len(code) > max_chars) else code
    try:
        html = restore_completed_streams(html)
    except Exception:
        logger.debug('Unrecognized HTML stream kept unchanged', exc_info=True)
    fragment = fragment_identifier(url)
    if fragment:
        try:
            rendering = scope.setdefault('rendering', {}) if scope is not None else None
            soup = _sanitized_soup(html, rendering=rendering)
            selected = select_fragment_html(soup, fragment)
            if selected:
                text = _extract_html_document(selected, max_chars, url)
                if text:
                    if scope is not None:
                        scope['fragment'] = fragment
                        scope['document_text'] = soup.get_text(' ', strip=True)
                    return text
        except Exception:
            logger.debug('HTML fragment extraction could not retain its scope', exc_info=True)
    return _extract_html_document(html, max_chars, url, scope=scope)


def _extract_html_document(html, max_chars, url, *, scope=None):
    main_text = None
    try:
        with _TRAFILATURA_LOCK:
            main_text = trafilatura.extract(
                _prepare_article_tree(html), include_comments=False, include_tables=True,
                no_fallback=False, favor_recall=True, deduplicate=LRUCache(maxsize=LRU_SIZE),
                include_links=True, include_formatting=True)
    except Exception as e:
        logger.warning('Trafilatura failed for %s: %s', url[:80], e, exc_info=True)
    rendering = scope.setdefault('rendering', {}) if scope is not None else None
    text, signals = _assemble_document(html, main_text, url, max_chars, rendering is not None)
    if signals:
        rendering.update(signals)
    return text


def _assemble_document(html, main_text, url, max_chars, want_rendering):
    payload: dict = {
        'action': 'extract_document',
        'html': html if isinstance(html, str) else '',
        'url': url if isinstance(url, str) else '',
        'want_rendering': bool(want_rendering),
    }
    if main_text is not None:
        payload['main_text'] = main_text
    if max_chars is not None:
        payload['max_chars'] = int(max_chars)
    out = _rb.call('extract-html', payload)
    return out.get('text'), out.get('rendering')


PYTHON_KERNELS = {'_assemble_document': _assemble_document}
if _native is not None:
    @functools.wraps(_assemble_document)
    def _assemble_document(html, main_text, url, max_chars, want_rendering):
        if (type(html) is str and type(url) is str
                and (main_text is None or type(main_text) is str)
                and (max_chars is None or type(max_chars) is int)):
            try:
                return _native.extract_document(html, main_text, url, max_chars, want_rendering)
            except UnicodeEncodeError:
                pass
        return PYTHON_KERNELS['_assemble_document'](html, main_text, url, max_chars, want_rendering)

_extract_links_from_soup = extract_links_from_soup
_extract_html_text = extract_html_text
