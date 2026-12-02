"""tofu_search.fetch.readers — Site-specific public-endpoint readers (Rust-backed)."""

from __future__ import annotations

import json
import os
import threading
from typing import List, Optional

from tofu_search._rust_bridge import bridge as _rb
from tofu_search.http_client import http_get
from tofu_search.log import get_logger

logger = get_logger(__name__)

_SYNDICATION_URL = 'https://cdn.syndication.twimg.com/tweet-result'

__all__ = [
    'SiteReader', 'TwitterReader', 'WikipediaReader', 'StackExchangeReader',
    'HackerNewsReader', 'GitHubApiReader', 'OpenAlexPaperReader',
    'register_reader', 'get_reader', 'get_readers',
]


class SiteReader:
    name = 'base'

    def matches(self, url: str) -> bool:
        return False

    def read(self, url: str, *, max_chars: Optional[int] = None, timeout: int = 15) -> Optional[str]:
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
            logger.debug('[Reader] %s.matches raised for %s: %s', getattr(reader, 'name', reader), url[:80], e)
    return None


def _js_number_to_string(val: float, radix: int) -> str:
    return _rb.call('readers', {'action': 'js_number_to_string', 'val': float(val), 'radix': int(radix)})


def _syndication_token(tweet_id: str) -> str:
    return _rb.call('readers', {'action': 'syndication_token', 'tweet_id': str(tweet_id)})


def extract_tweet_id(url: str) -> Optional[str]:
    return _rb.call('readers', {'action': 'extract_tweet_id', 'url': url or ''})


def parse_tweet_result(data: dict, url: str = '') -> Optional[str]:
    if not isinstance(data, dict) or not data:
        return None
    return _rb.call('readers', {'action': 'parse_tweet_result', 'data': data}, sanitize=True, strict=False)


class _RustApiReader(SiteReader):
    """Shared HTTP seam executing Rust-planned requests and Rust formatting."""

    def _plan(self, url: str) -> Optional[dict]:
        payload: dict = {'action': 'plan_reader_request', 'reader': self.name, 'url': url or ''}
        if self.name == 'github_api':
            token = (os.environ.get('GITHUB_TOKEN') or os.environ.get('GH_TOKEN') or '').strip()
            if token:
                payload['github_token'] = token
        return _rb.call('fetch_ops', payload)

    def matches(self, url: str) -> bool:
        return self._plan(url) is not None

    def read(self, url: str, *, max_chars: Optional[int] = None, timeout: int = 15) -> Optional[str]:
        plan = self._plan(url)
        if not plan:
            return None
        headers = plan.get('headers')
        candidates = [(plan['url'], plan.get('params'))]
        if plan.get('fallback_url'):
            candidates.append((plan['fallback_url'], None))
        for target_url, params in candidates:
            kw: dict = {'timeout': timeout}
            if params is not None:
                kw['params'] = params
            if headers is not None:
                kw['headers'] = headers
            try:
                resp = http_get(target_url, **kw)
            except Exception as e:
                logger.debug('[Reader:%s] request failed %s: %s', self.name, url[:80], e)
                continue
            if not resp.ok:
                continue
            body = getattr(resp, 'text', None)
            if not isinstance(body, str) or not body:
                try:
                    body = json.dumps(resp.json(), ensure_ascii=False)
                except Exception:
                    continue
            secondary_body = ''
            if plan.get('secondary_url'):
                skw: dict = {'timeout': timeout}
                if plan.get('secondary_params') is not None:
                    skw['params'] = plan['secondary_params']
                if headers is not None:
                    skw['headers'] = headers
                try:
                    sresp = http_get(plan['secondary_url'], **skw)
                    if sresp.ok:
                        secondary_body = sresp.text or ''
                except Exception:
                    secondary_body = ''
            text = _rb.call('fetch_ops', {
                'action': 'format_reader_response',
                'reader': self.name, 'url': url or '', 'body': body,
                'secondary_body': secondary_body, 'kind': plan.get('kind') or 'issue',
                'max_chars': int(max_chars or 0),
            })
            if text:
                logger.info('[Reader:%s] HIT %s (%d chars)', self.name, plan.get('id', ''), len(text))
                return text
        return None


class TwitterReader(_RustApiReader):
    name = 'twitter'


class WikipediaReader(_RustApiReader):
    name = 'wikipedia'

    @staticmethod
    def _parse_url(url: str) -> Optional[tuple[str, str]]:
        row = _rb.call('readers', {'action': 'parse_wikipedia_url', 'url': url or ''})
        return (row[0], row[1]) if row else None


class StackExchangeReader(_RustApiReader):
    name = 'stackexchange'

    @staticmethod
    def _parse_url(url: str) -> Optional[tuple[str, str]]:
        row = _rb.call('readers', {'action': 'parse_stackexchange_url', 'url': url or ''})
        return (row[0], row[1]) if row else None


class HackerNewsReader(_RustApiReader):
    name = 'hackernews'

    @staticmethod
    def _extract_id(url: str) -> Optional[str]:
        return _rb.call('readers', {'action': 'extract_hn_id', 'url': url or ''})


class GitHubApiReader(_RustApiReader):
    name = 'github_api'

    @staticmethod
    def _parse_url(url: str) -> Optional[tuple[str, str, str, str]]:
        row = _rb.call('readers', {'action': 'parse_github_api_url', 'url': url or ''})
        return (row[0], row[1], row[2], row[3]) if row else None


class OpenAlexPaperReader(_RustApiReader):
    name = 'openalex'

    @staticmethod
    def _api_url(url: str) -> Optional[str]:
        return _rb.call('readers', {'action': 'openalex_paper_api_url', 'url': url or ''})


_DEFAULT_READER_CLASSES = (
    TwitterReader, WikipediaReader, StackExchangeReader,
    HackerNewsReader, GitHubApiReader, OpenAlexPaperReader,
)


def install_default_readers() -> None:
    with _lock:
        existing = {type(r) for r in _readers}
        missing = [cls for cls in _DEFAULT_READER_CLASSES if cls not in existing]
    for cls in missing:
        register_reader(cls())


install_default_readers()
