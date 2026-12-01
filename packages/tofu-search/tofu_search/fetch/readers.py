"""tofu_search.fetch.readers — Site-specific "reader" handlers.

A *reader* turns a URL that the anonymous HTTP/Playwright pipeline cannot
usefully extract (JS-only social apps, login walls) into a clean text block by
hitting a public, no-login data endpoint instead of scraping the page shell.

This is the middle tier of the fetch policy:

    skip (never fetch)  →  reader-handled (public text endpoint)  →  normal fetch

Design mirrors :mod:`tofu_search.providers`: an extensible registry (domain →
handler), NOT an if/else chain, so new sites are added by registering another
:class:`SiteReader`. A reader ``matches`` a URL and ``read`` returns extracted
text or ``None`` (miss → the caller falls through to the normal pipeline / skip
policy). Readers own only their public data endpoint; they reuse
:func:`tofu_search.http_client.http_get` for transport — no duplicated request
logic.

The first reader is :class:`TwitterReader`, which reads a tweet/status URL via
the Twitter syndication endpoint (``cdn.syndication.twimg.com/tweet-result``).
That endpoint requires no login; its ``token`` query param is not
server-validated (a random string works), but we generate the canonical token
(Vercel react-tweet's algorithm) for forward-compatibility.
"""

from __future__ import annotations

import collections
import math
import os
import re
import threading
from typing import List, Optional
from urllib.parse import parse_qs, unquote, urlparse

from tofu_search._native_kernels import (
    format_github_item,
    format_hn_thread,
    format_openalex_work,
    format_stackexchange_qa,
    format_wikipedia_extract,
)
from tofu_search.http_client import http_get
from tofu_search.log import get_logger

logger = get_logger(__name__)

# Compliant User-Agent required by Wikimedia, OpenAlex polite pool, and GitHub API.
_API_READER_UA = 'TofuSearch/0.12 (+https://github.com/tofu-search)'
_API_HEADERS = {'User-Agent': _API_READER_UA, 'Accept': 'application/json'}

__all__ = [
    'SiteReader',
    'TwitterReader',
    'WikipediaReader',
    'StackExchangeReader',
    'HackerNewsReader',
    'GitHubApiReader',
    'OpenAlexPaperReader',
    'register_reader',
    'get_reader',
    'get_readers',
]


# ═══════════════════════════════════════════════════════
#  Reader interface + registry
# ═══════════════════════════════════════════════════════

class SiteReader:
    """Base class for a site-specific public-endpoint reader.

    Subclass and override :meth:`matches` and :meth:`read`. A reader must be
    cheap to construct and thread-safe (readers are shared process-wide).
    """

    name = 'base'

    def matches(self, url: str) -> bool:
        """Return True when this reader can handle ``url``."""
        return False

    def read(self, url: str, *, max_chars: Optional[int] = None,
             timeout: int = 15) -> Optional[str]:
        """Return extracted text for ``url``, or None on any miss/failure."""
        return None


_lock = threading.Lock()
_readers: List[SiteReader] = []


def register_reader(reader: SiteReader) -> None:
    """Append a reader to the registry (first-match-wins on lookup)."""
    with _lock:
        _readers.append(reader)
    logger.info('[Reader] registered %s', getattr(reader, 'name', reader))


def get_readers() -> List[SiteReader]:
    """Return a snapshot of the registered readers."""
    with _lock:
        return list(_readers)


def get_reader(url: str) -> Optional[SiteReader]:
    """Return the first registered reader whose ``matches(url)`` is True.

    Defended: a reader whose ``matches`` raises is skipped (logged at debug),
    so a buggy reader degrades to the normal pipeline rather than crashing it.
    """
    for reader in get_readers():
        try:
            if reader.matches(url):
                return reader
        except Exception as e:
            logger.debug('[Reader] %s.matches raised for %s: %s',
                         getattr(reader, 'name', reader), url[:80], e)
    return None


# ═══════════════════════════════════════════════════════
#  Twitter / X syndication reader
# ═══════════════════════════════════════════════════════

_SYNDICATION_URL = 'https://cdn.syndication.twimg.com/tweet-result'

# x.com / twitter.com status URL → tweet id. Accepts www./mobile. subdomains,
# /<user>/status/<id> and /i/web/status/<id> shapes, trailing junk tolerated.
_STATUS_RE = re.compile(
    r'^https?://(?:[\w-]+\.)*(?:twitter|x)\.com/'
    r'(?:[^/]+/status|i/web/status)/(?P<id>\d+)',
    re.IGNORECASE,
)

# The feature flags react-tweet sends; the endpoint wants them present.
_FEATURES = ';'.join([
    'tfw_timeline_list:',
    'tfw_follower_count_sunset:true',
    'tfw_tweet_edit_backend:on',
    'tfw_refsrc_session:on',
    'tfw_fosnr_soft_interventions_enabled:on',
    'tfw_show_birdwatch_pivots_enabled:on',
    'tfw_show_business_verified_badge:on',
    'tfw_duplicate_scribes_to_settings:on',
    'tfw_use_profile_image_shape_enabled:on',
    'tfw_show_blue_verified_badge:on',
    'tfw_legacy_timeline_sunset:true',
    'tfw_show_gov_verified_badge:on',
    'tfw_show_business_affiliate_badge:on',
    'tfw_tweet_edit_frontend:on',
])


def _js_number_to_string(val: float, radix: int) -> str:
    """Port of V8's ``Number.prototype.toString(radix)`` (ES5 §9.8.1).

    Needed to reproduce Vercel react-tweet's token generator byte-for-byte.
    Adapted from yt-dlp's ``jsinterp.js_number_to_string`` (Unlicense).
    """
    if math.isnan(val):
        return 'NaN'
    if val == 0:
        return '0'
    if math.isinf(val):
        return '-Infinity' if val < 0 else 'Infinity'

    ALPHABET = b'0123456789abcdefghijklmnopqrstuvwxyz.-'

    result: collections.deque = collections.deque()
    sign = val < 0
    val = abs(val)
    fraction, integer = math.modf(val)
    delta = max(math.nextafter(.0, math.inf), math.ulp(val) / 2)

    if fraction >= delta:
        result.append(-2)  # '.'
    while fraction >= delta:
        delta *= radix
        fraction, digit = math.modf(fraction * radix)
        result.append(int(digit))
        needs_rounding = fraction > 0.5 or (fraction == 0.5 and int(digit) & 1)
        if needs_rounding and fraction + delta > 1:
            for index in reversed(range(1, len(result))):
                if result[index] + 1 < radix:
                    result[index] += 1
                    break
                result.pop()
            else:
                integer += 1
            break

    integer, digit = divmod(int(integer), radix)
    result.appendleft(digit)
    while integer > 0:
        integer, digit = divmod(integer, radix)
        result.appendleft(digit)

    if sign:
        result.appendleft(-1)  # '-'

    return bytes(ALPHABET[d] for d in result).decode('ascii')


def _syndication_token(tweet_id: str) -> str:
    """Reproduce ``((id/1e15)*PI).toString(36).replace(/(0+|\\.)/g,'')``."""
    raw = _js_number_to_string((int(tweet_id) / 1e15) * math.pi, 36)
    return raw.translate(str.maketrans(dict.fromkeys('0.')))


def extract_tweet_id(url: str) -> Optional[str]:
    """Return the numeric tweet id from a status URL, or None if not one.

    A non-status x.com/twitter.com URL (home, profile, /search) returns None,
    so it falls through to the normal skip/fetch policy.
    """
    m = _STATUS_RE.match(url or '')
    return m.group('id') if m else None


def _format_one(tweet: dict) -> str:
    """Format a single tweet dict (author line + body) — no nested tweets."""
    user = tweet.get('user') or {}
    name = (user.get('name') or '').strip()
    screen = (user.get('screen_name') or '').strip()
    created = (tweet.get('created_at') or '').strip()
    text = (tweet.get('text') or '').strip()

    who = name
    if screen:
        who = f'{name} (@{screen})' if name else f'@{screen}'
    header = who or 'Unknown author'
    if created:
        header = f'{header} · {created}'
    return f'{header}\n\n{text}'.strip()


def parse_tweet_result(data: dict, url: str = '') -> Optional[str]:
    """Turn a ``tweet-result`` JSON payload into a clean text block.

    Handles tombstones (deleted) and empty (not-found) payloads → None. Inlines
    a parent (reply-to) or quoted tweet when present, since the syndication
    endpoint embeds them. Pure function — unit-tested against fixtures.
    """
    if not isinstance(data, dict) or not data:
        return None
    typename = data.get('__typename')
    if typename == 'TweetTombstone':
        logger.debug('[Reader:twitter] tombstone (deleted/unavailable) — %s', url[:80])
        return None
    # A valid tweet payload has text; guard against unexpected shapes.
    if not (data.get('text') or data.get('user')):
        logger.debug('[Reader:twitter] payload has no tweet text — %s', url[:80])
        return None

    parts = [_format_one(data)]

    parent = data.get('parent')
    if isinstance(parent, dict) and parent.get('text'):
        parts.append('— In reply to —\n' + _format_one(parent))

    quoted = data.get('quoted_tweet')
    if isinstance(quoted, dict) and quoted.get('text'):
        parts.append('— Quoting —\n' + _format_one(quoted))

    return '\n\n'.join(parts).strip() or None


class TwitterReader(SiteReader):
    """Read a tweet/status URL via the public Twitter syndication endpoint."""

    name = 'twitter'

    def matches(self, url: str) -> bool:
        return extract_tweet_id(url) is not None

    def read(self, url: str, *, max_chars: Optional[int] = None,
             timeout: int = 15) -> Optional[str]:
        tweet_id = extract_tweet_id(url)
        if not tweet_id:
            return None
        params = {
            'id': tweet_id,
            'lang': 'en',
            'features': _FEATURES,
            'token': _syndication_token(tweet_id),
        }
        try:
            resp = http_get(_SYNDICATION_URL, params=params, timeout=timeout)
        except Exception as e:
            logger.warning('[Reader:twitter] request failed id=%s — %s: %s',
                           tweet_id, url[:80], e)
            return None
        if not resp.ok:
            logger.info('[Reader:twitter] HTTP %d id=%s — %s',
                        resp.status_code, tweet_id, url[:80])
            return None
        try:
            data = resp.json()
        except Exception as e:
            logger.warning('[Reader:twitter] bad JSON id=%s — %s: %s',
                           tweet_id, url[:80], e)
            return None

        text = parse_tweet_result(data, url)
        if not text:
            logger.info('[Reader:twitter] MISS (tombstone/empty) id=%s — %s',
                        tweet_id, url[:80])
            return None
        logger.info('[Reader:twitter] HIT id=%s (%d chars) — %s',
                    tweet_id, len(text), url[:80])
        if max_chars and len(text) > max_chars:
            return text[:max_chars] + '\n[…truncated]'
        return text


def _truncate_reader_text(text: str, max_chars: Optional[int]) -> str:
    if max_chars and len(text) > max_chars:
        return text[:max_chars] + '\n[…truncated]'
    return text


# ═══════════════════════════════════════════════════════
#  Wikipedia official MediaWiki API reader
# ═══════════════════════════════════════════════════════

_WIKIPEDIA_RE = re.compile(
    r'^https?://(?P<lang>[a-z]{2,12})(?:\.m)?\.wikipedia\.org/wiki/(?P<title>[^#?]+)',
    re.IGNORECASE,
)
_WIKIPEDIA_SKIP_PREFIXES = (
    'special:', 'file:', 'image:', 'category:', 'talk:', 'help:',
    'wikipedia:', 'template:', 'user:', 'portal:', 'module:', 'mediawiki:',
)


class WikipediaReader(SiteReader):
    """Read Wikipedia articles via the official MediaWiki extracts API.

    Wikimedia rate-limits generic browser scraping UAs (HTTP 429) while serving
    clean plaintext via ``/w/api.php`` to compliant User-Agents in ~1s.
    """

    name = 'wikipedia'

    @staticmethod
    def _parse_url(url: str) -> Optional[tuple[str, str]]:
        m = _WIKIPEDIA_RE.match(url or '')
        if not m:
            return None
        title = unquote(m.group('title')).strip()
        if not title or title.lower().startswith(_WIKIPEDIA_SKIP_PREFIXES):
            return None
        return m.group('lang').lower(), title

    def matches(self, url: str) -> bool:
        return self._parse_url(url) is not None

    def read(self, url: str, *, max_chars: Optional[int] = None,
             timeout: int = 15) -> Optional[str]:
        parsed = self._parse_url(url)
        if not parsed:
            return None
        lang, title = parsed
        api_url = f'https://{lang}.wikipedia.org/w/api.php'
        params = {
            'action': 'query',
            'prop': 'extracts',
            'explaintext': '1',
            'redirects': '1',
            'format': 'json',
            'titles': title.replace('_', ' '),
        }
        try:
            resp = http_get(api_url, params=params, headers=_API_HEADERS, timeout=timeout)
        except Exception as e:
            logger.debug('[Reader:wikipedia] request failed %s: %s', url[:80], e)
            return None
        if not resp.ok:
            logger.debug('[Reader:wikipedia] HTTP %d — %s', resp.status_code, url[:80])
            return None
        text = format_wikipedia_extract(resp.text, url)
        if not text:
            return None
        logger.info('[Reader:wikipedia] HIT %s:%s (%d chars)', lang, title[:60], len(text))
        return _truncate_reader_text(text, max_chars)


# ═══════════════════════════════════════════════════════
#  Stack Exchange official v2.3 API reader
# ═══════════════════════════════════════════════════════

_SE_HOST_SITE = {
    'stackoverflow.com': 'stackoverflow',
    'www.stackoverflow.com': 'stackoverflow',
    'serverfault.com': 'serverfault',
    'superuser.com': 'superuser',
    'askubuntu.com': 'askubuntu',
    'mathoverflow.net': 'mathoverflow',
}
_SE_QUESTION_RE = re.compile(r'^/questions/(?P<id>\d+)(?:/|$)')


class StackExchangeReader(SiteReader):
    """Read Stack Overflow / Stack Exchange Q&A via the official v2.3 API."""

    name = 'stackexchange'

    @staticmethod
    def _parse_url(url: str) -> Optional[tuple[str, str]]:
        p = urlparse(url or '')
        if p.scheme not in ('http', 'https') or not p.hostname:
            return None
        host = p.hostname.lower()
        site = _SE_HOST_SITE.get(host)
        if site is None and host.endswith('.stackexchange.com'):
            sub = host[:-len('.stackexchange.com')]
            if sub and '.' not in sub:
                site = sub
        if not site:
            return None
        m = _SE_QUESTION_RE.match(p.path or '')
        if not m:
            return None
        return site, m.group('id')

    def matches(self, url: str) -> bool:
        return self._parse_url(url) is not None

    def read(self, url: str, *, max_chars: Optional[int] = None,
             timeout: int = 15) -> Optional[str]:
        parsed = self._parse_url(url)
        if not parsed:
            return None
        site, qid = parsed
        base_url = f'https://api.stackexchange.com/2.3/questions/{qid}'
        q_params = {'site': site, 'filter': 'withbody'}
        a_params = {'site': site, 'order': 'desc', 'sort': 'votes',
                    'pagesize': '5', 'filter': 'withbody'}
        try:
            q_resp = http_get(base_url, params=q_params, headers=_API_HEADERS, timeout=timeout)
        except Exception as e:
            logger.debug('[Reader:stackexchange] request failed %s: %s', url[:80], e)
            return None
        if not q_resp.ok:
            return None
        answers_text = ''
        try:
            a_resp = http_get(f'{base_url}/answers', params=a_params,
                              headers=_API_HEADERS, timeout=timeout)
            if a_resp.ok:
                answers_text = a_resp.text
        except Exception:
            answers_text = ''
        text = format_stackexchange_qa(q_resp.text, answers_text)
        if not text:
            return None
        logger.info('[Reader:stackexchange] HIT %s/%s (%d chars)', site, qid, len(text))
        return _truncate_reader_text(text, max_chars)


# ═══════════════════════════════════════════════════════
#  Hacker News official Algolia / Firebase API reader
# ═══════════════════════════════════════════════════════

class HackerNewsReader(SiteReader):
    """Read Hacker News discussions via Algolia HN API (with Firebase fallback)."""

    name = 'hackernews'

    @staticmethod
    def _extract_id(url: str) -> Optional[str]:
        p = urlparse(url or '')
        if p.scheme not in ('http', 'https') or (p.hostname or '').lower() != 'news.ycombinator.com':
            return None
        if p.path.rstrip('/') != '/item':
            return None
        vals = parse_qs(p.query).get('id') or []
        return vals[0] if vals and vals[0].isdigit() else None

    def matches(self, url: str) -> bool:
        return self._extract_id(url) is not None

    def read(self, url: str, *, max_chars: Optional[int] = None,
             timeout: int = 15) -> Optional[str]:
        item_id = self._extract_id(url)
        if not item_id:
            return None
        try:
            resp = http_get(f'https://hn.algolia.com/api/v1/items/{item_id}',
                            headers=_API_HEADERS, timeout=timeout)
            if resp.ok:
                text = format_hn_thread(resp.text, [])
                if text:
                    logger.info('[Reader:hackernews] HIT algolia id=%s (%d chars)',
                                item_id, len(text))
                    return _truncate_reader_text(text, max_chars)
        except Exception as e:
            logger.debug('[Reader:hackernews] algolia failed id=%s: %s', item_id, e)
        try:
            resp = http_get(f'https://hacker-news.firebaseio.com/v0/item/{item_id}.json',
                            headers=_API_HEADERS, timeout=timeout)
            if resp.ok:
                text = format_hn_thread(resp.text, [])
                if text:
                    logger.info('[Reader:hackernews] HIT firebase id=%s (%d chars)',
                                item_id, len(text))
                    return _truncate_reader_text(text, max_chars)
        except Exception as e:
            logger.debug('[Reader:hackernews] firebase failed id=%s: %s', item_id, e)
        return None


# ═══════════════════════════════════════════════════════
#  GitHub REST API reader (issues, pull requests, releases)
# ═══════════════════════════════════════════════════════

_GH_ITEM_RE = re.compile(
    r'^https?://(?:www\.)?github\.com/(?P<owner>[^/]+)/(?P<repo>[^/]+)/'
    r'(?:(?P<kind>issues|pull)/(?P<num>\d+)|releases/tag/(?P<tag>[^/?#]+))',
    re.IGNORECASE,
)


class GitHubApiReader(SiteReader):
    """Read GitHub issues, pull requests, and release notes via api.github.com."""

    name = 'github_api'

    @staticmethod
    def _parse_url(url: str) -> Optional[tuple[str, str, str, str]]:
        m = _GH_ITEM_RE.match(url or '')
        if not m:
            return None
        owner, repo = m.group('owner'), m.group('repo')
        if m.group('num'):
            kind = 'pull' if m.group('kind').lower() == 'pull' else 'issue'
            return owner, repo, kind, m.group('num')
        return owner, repo, 'release', unquote(m.group('tag'))

    def matches(self, url: str) -> bool:
        return self._parse_url(url) is not None

    def read(self, url: str, *, max_chars: Optional[int] = None,
             timeout: int = 15) -> Optional[str]:
        parsed = self._parse_url(url)
        if not parsed:
            return None
        owner, repo, kind, ref = parsed
        headers = {**_API_HEADERS, 'Accept': 'application/vnd.github+json'}
        token = (os.environ.get('GITHUB_TOKEN') or os.environ.get('GH_TOKEN') or '').strip()
        if token:
            headers['Authorization'] = f'Bearer {token}'
        if kind == 'release':
            api_url = f'https://api.github.com/repos/{owner}/{repo}/releases/tags/{ref}'
            comments_url = ''
        else:
            api_url = f'https://api.github.com/repos/{owner}/{repo}/issues/{ref}'
            comments_url = f'{api_url}/comments'
        try:
            resp = http_get(api_url, headers=headers, timeout=timeout)
        except Exception as e:
            logger.debug('[Reader:github_api] request failed %s: %s', url[:80], e)
            return None
        if not resp.ok:
            return None
        comments_text = ''
        if comments_url:
            try:
                c_resp = http_get(comments_url, params={'per_page': '10'},
                                  headers=headers, timeout=timeout)
                if c_resp.ok:
                    comments_text = c_resp.text
            except Exception:
                comments_text = ''
        text = format_github_item(resp.text, comments_text, kind)
        if not text:
            return None
        logger.info('[Reader:github_api] HIT %s/%s %s/%s (%d chars)',
                    owner, repo, kind, ref, len(text))
        return _truncate_reader_text(text, max_chars)


# ═══════════════════════════════════════════════════════
#  OpenAlex academic paper reader (doi.org / openalex.org)
# ═══════════════════════════════════════════════════════

_DOI_URL_RE = re.compile(r'^https?://(?:dx\.)?doi\.org/(?P<doi>10\.\d{4,}/[^\s#?]+)', re.IGNORECASE)
_OPENALEX_URL_RE = re.compile(r'^https?://(?:www\.)?openalex\.org/(?P<wid>W\d+)(?:[/?#]|$)', re.IGNORECASE)


class OpenAlexPaperReader(SiteReader):
    """Read DOI and OpenAlex paper links via the keyless OpenAlex Works API."""

    name = 'openalex'

    @staticmethod
    def _api_url(url: str) -> Optional[str]:
        m = _DOI_URL_RE.match(url or '')
        if m:
            return f"https://api.openalex.org/works/https://doi.org/{m.group('doi')}"
        m = _OPENALEX_URL_RE.match(url or '')
        if m:
            return f"https://api.openalex.org/works/{m.group('wid')}"
        return None

    def matches(self, url: str) -> bool:
        return self._api_url(url) is not None

    def read(self, url: str, *, max_chars: Optional[int] = None,
             timeout: int = 15) -> Optional[str]:
        api_url = self._api_url(url)
        if not api_url:
            return None
        try:
            resp = http_get(api_url, headers=_API_HEADERS, timeout=timeout)
        except Exception as e:
            logger.debug('[Reader:openalex] request failed %s: %s', url[:80], e)
            return None
        if not resp.ok:
            return None
        text = format_openalex_work(resp.text)
        if not text:
            return None
        logger.info('[Reader:openalex] HIT %s (%d chars)', url[:80], len(text))
        return _truncate_reader_text(text, max_chars)


_DEFAULT_READER_CLASSES = (
    TwitterReader,
    WikipediaReader,
    StackExchangeReader,
    HackerNewsReader,
    GitHubApiReader,
    OpenAlexPaperReader,
)


def install_default_readers() -> None:
    """Register the built-in readers exactly once (idempotent)."""
    with _lock:
        existing = {type(r) for r in _readers}
        missing = [cls for cls in _DEFAULT_READER_CLASSES if cls not in existing]
    for cls in missing:
        register_reader(cls())


# Register built-ins on import — a bare `import tofu_search` unlocks the
# reader tier with no host wiring required.
install_default_readers()
