"""HTML content, metadata, fragment, and code-blob extraction routed to Rust.

Publication date extraction, GitHub code-blob extraction, DOM sanitization,
supplemental tables/code/buttons, link ranking, and readability extraction all
run in Rust (``rust/src/html/extract.rs`` & ``rust/src/readability.rs``).
"""

from __future__ import annotations

import functools
import importlib
import re
import threading
from urllib.parse import urljoin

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

__all__ = [
    'extract_html_publish_date',
    'extract_links_from_soup',
    'extract_html_text',
]


def extract_html_publish_date(html):
    """Extract publication date ('YYYY-MM-DD' or '') from HTML via Rust."""
    if not html:
        return ''
    if isinstance(html, bytes):
        html = html.decode('utf-8', errors='replace')
    elif not isinstance(html, str):
        html = str(html)
    return _rb.call('extract-html', {'action': 'extract_publish_date', 'html': html[:50_000]})


def extract_links_from_soup(soup, base_url=''):
    """Extract meaningful links from a parsed soup element."""
    links = []
    seen_urls = set()
    for a in soup.find_all('a', href=True):
        href = a['href'].strip()
        if not href or href.startswith(('#', 'javascript:', 'mailto:', 'tel:')):
            continue
        if base_url and not href.startswith(('http://', 'https://')):
            href = urljoin(base_url, href)
        if href in seen_urls:
            continue
        seen_urls.add(href)
        text = a.get_text(strip=True)
        if not text or len(text) < 2:
            continue
        if text.lower() in ('home', 'back', 'top', 'skip', '↑', '←', '→', '↓', '#'):
            continue
        links.append(f'- [{text}]({href})')
    return links


def _try_extract_github_blob(html_text, url=''):
    """Extract source code from a GitHub blob page's embedded JSON via Rust."""
    return _rb.call('extract-html', {'action': 'extract_github_blob', 'html': html_text or ''})


def _try_extract_code_blob(html_text, url):
    """Try to extract source code from a code-hosting page via Rust."""
    if not url:
        return None
    return _rb.call('extract-html', {
        'action': 'extract_code_blob',
        'html': html_text or '',
        'url': str(url),
    })


_INLINE_VALUE_TAGS = frozenset({
    'a', 'abbr', 'b', 'bdi', 'bdo', 'br', 'cite', 'code', 'data', 'del', 'dfn',
    'em', 'i', 'img', 'ins', 'kbd', 'mark', 'q', 'ruby', 's', 'samp', 'small',
    'span', 'strong', 'sub', 'sup', 'time', 'u', 'var', 'wbr',
})
_PROTECTED_VALUE_ANCESTORS = frozenset({
    'nav', 'header', 'footer', 'aside', 'form', 'svg', 'math', 'pre', 'code', 'table',
})
_DISPLAY_NONE = re.compile(r'display\s*:\s*none', re.I)
_NOISE_CLASS_NAME = re.compile(r'\b(cookie|popup|modal|banner|advert|sidebar|menu|nav)\b', re.I)
_CLASS_CSS_VALUE = re.compile(r'\[[^\]]*\]')


def _explicitly_hidden(element):
    return (
        element.get('hidden') is not None
        or str(element.get('aria-hidden', '')).strip().lower() == 'true'
        or bool(_DISPLAY_NONE.search(str(element.get('style', ''))))
    )


def _noise_class(value):
    return bool(value) and bool(_NOISE_CLASS_NAME.search(_CLASS_CSS_VALUE.sub('', value)))


def _prepare_article_tree(html):
    tree = trafilatura.load_html(html)
    if tree is None:
        return None
    for element in list(tree.iter()):
        if _explicitly_hidden(element):
            if element is tree:
                return None
            element.drop_tree()

    def value_cell(element):
        return element.tag == 'div' and all(
            not isinstance(child.tag, str) or child.tag in _INLINE_VALUE_TAGS
            for child in element.iterdescendants())

    def preserve_run(parent, cells):
        def has_unlinked_words(cell):
            return any(re.search(r'\w', text) for text in
                       cell.xpath('.//text()[not(ancestor::a)]'))

        if sum(has_unlinked_words(cell) for cell in cells) < 2:
            return
        paragraph = parent.makeelement('p')
        position = parent.index(cells[0])
        for index, cell in enumerate(cells):
            cell.tag = 'span'
            parent.remove(cell)
            paragraph.append(cell)
            if index + 1 < len(cells):
                paragraph.append(parent.makeelement('br'))
        parent.insert(position, paragraph)

    for parent in reversed(list(tree.iter())):
        if parent.tag not in {'div', 'section', 'main', 'article'}:
            continue
        if any(ancestor.tag in _PROTECTED_VALUE_ANCESTORS for ancestor in parent.iterancestors()):
            continue
        run = []
        for child in list(parent):
            if value_cell(child):
                run.append(child)
            else:
                preserve_run(parent, run)
                run = []
        preserve_run(parent, run)
    return tree


def _sanitized_soup(html, *, rendering=None):
    soup = _get_bs4()(html, 'html.parser')
    requires_javascript = javascript_notice(soup) if rendering is not None else False
    for tag in ('script', 'style', 'nav', 'header', 'footer', 'aside', 'iframe',
                'noscript', 'form', 'svg', 'input', 'select', 'textarea'):
        for element in soup.find_all(tag):
            element.decompose()
    for element in soup.find_all(_explicitly_hidden):
        element.decompose()
    for element in soup.find_all(class_=_noise_class):
        element.decompose()
    if rendering is not None:
        rendering.update(rendering_signals(soup, requires_javascript=requires_javascript))
    return soup


def extract_html_text(html, max_chars, url='', *, scope=None):
    """Extract readable source, focusing a recognized URL fragment when possible."""
    if scope is not None:
        scope.pop('fragment', None)
        scope.pop('document_text', None)
        scope.pop('rendering', None)

    code = _try_extract_code_blob(html, url)
    if code:
        if max_chars and len(code) > max_chars:
            code = code[:max_chars] + '\n[…truncated]'
        return code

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
            main_text = trafilatura.extract(_prepare_article_tree(html),
                                            include_comments=False, include_tables=True,
                                            no_fallback=False, favor_recall=True,
                                            deduplicate=LRUCache(maxsize=LRU_SIZE),
                                            include_links=True,
                                            include_formatting=True)
    except Exception as e:
        logger.warning('Trafilatura failed for %s: %s', url[:80], e, exc_info=True)

    rendering = scope.setdefault('rendering', {}) if scope is not None else None
    text, signals = _assemble_document(html, main_text, url, max_chars, rendering is not None)
    if signals:
        rendering.update(signals)
    return text


def _assemble_document(html, main_text, url, max_chars, want_rendering):
    """DOM sanitization, supplemental tables/code/buttons, and ranked links via Rust."""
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
                return _native.extract_document(html, main_text, url, max_chars,
                                                want_rendering)
            except UnicodeEncodeError:
                pass
        return PYTHON_KERNELS['_assemble_document'](html, main_text, url, max_chars,
                                                    want_rendering)


_extract_links_from_soup = extract_links_from_soup
_extract_html_text = extract_html_text
