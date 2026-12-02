"""tofu_search.fetch.readers — Site-specific public-endpoint readers (Rust-backed)."""

from __future__ import annotations

import os
import threading
from typing import List, Optional

from tofu_search._native_kernels import (
    format_github_item,
    format_hn_thread,
    format_openalex_work,
    format_stackexchange_qa,
    format_wikipedia_extract,
)
from tofu_search._rust_bridge import bridge as _rb
from tofu_search.http_client import http_get
from tofu_search.log import get_logger

logger = get_logger(__name__)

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


class SiteReader:
    """Base class for a site-specific public-endpoint reader."""

    name = 'base'

    def matches(self, url: str) -> bool:
        return False

    def read(self, url: str, *, max_chars: Optional[int] = None,
             timeout: int = 15) -> Optional[str]:
        return None


_lock = threading.Lock()
_readers: List[SiteReader] = []


def register_reader(reader: SiteReader) -> None:
    with _lock:
        _readers.append(reader)
    logger.info('[Reader] registered %s', getattr(reader, 'name', reader))


def get_readers() -> List[SiteReader]:
    with _lock:
        return list(_readers)


def get_reader(url: str) -> Optional[SiteReader]:
    for reader in get_readers():
        try:
            if reader.matches(url):
                return reader
        except Exception as e:
            logger.debug('[Reader] %s.matches raised for %s: %s',
                         getattr(reader, 'name', reader), url[:80], e)
    return None


_SYNDICATION_URL = 'https://cdn.syndication.twimg.com/tweet-result'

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
    return _rb.call('readers', {
        'action': 'js_number_to_string',
        'val': float(val),
        'radix': int(radix),
    })


def _syndication_token(tweet_id: str) -> str:
    return _rb.call('readers', {
        'action': 'syndication_token',
        'tweet_id': str(tweet_id),
    })


def extract_tweet_id(url: str) -> Optional[str]:
    return _rb.call('readers', {
        'action': 'extract_tweet_id',
        'url': url or '',
    })


def parse_tweet_result(data: dict, url: str = '') -> Optional[str]:
    if not isinstance(data, dict) or not data:
        return None
    out = _rb.call('readers', {
        'action': 'parse_tweet_result',
        'data': data,
    }, sanitize=True, strict=False)
    if out is None:
        logger.debug('[Reader:twitter] tombstone/empty — %s', url[:80])
    return out


def _truncate_reader_text(text: str, max_chars: Optional[int]) -> str:
    if max_chars and len(text) > max_chars:
        return text[:max_chars] + '\n[…truncated]'
    return text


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
        return _truncate_reader_text(text, max_chars)


class WikipediaReader(SiteReader):
    """Read Wikipedia articles via the official MediaWiki extracts API."""

    name = 'wikipedia'

    @staticmethod
    def _parse_url(url: str) -> Optional[tuple[str, str]]:
        row = _rb.call('readers', {'action': 'parse_wikipedia_url', 'url': url or ''})
        return (row[0], row[1]) if row else None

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


class StackExchangeReader(SiteReader):
    """Read Stack Overflow / Stack Exchange Q&A via the official v2.3 API."""

    name = 'stackexchange'

    @staticmethod
    def _parse_url(url: str) -> Optional[tuple[str, str]]:
        row = _rb.call('readers', {'action': 'parse_stackexchange_url', 'url': url or ''})
        return (row[0], row[1]) if row else None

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


class HackerNewsReader(SiteReader):
    """Read Hacker News discussions via Algolia HN API (with Firebase fallback)."""

    name = 'hackernews'

    @staticmethod
    def _extract_id(url: str) -> Optional[str]:
        return _rb.call('readers', {'action': 'extract_hn_id', 'url': url or ''})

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


class GitHubApiReader(SiteReader):
    """Read GitHub issues, pull requests, and release notes via api.github.com."""

    name = 'github_api'

    @staticmethod
    def _parse_url(url: str) -> Optional[tuple[str, str, str, str]]:
        row = _rb.call('readers', {'action': 'parse_github_api_url', 'url': url or ''})
        return (row[0], row[1], row[2], row[3]) if row else None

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


class OpenAlexPaperReader(SiteReader):
    """Read DOI and OpenAlex paper links via the keyless OpenAlex Works API."""

    name = 'openalex'

    @staticmethod
    def _api_url(url: str) -> Optional[str]:
        return _rb.call('readers', {'action': 'openalex_paper_api_url', 'url': url or ''})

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


install_default_readers()
