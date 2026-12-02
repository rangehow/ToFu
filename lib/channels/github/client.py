"""GitHub REST client for the channel adapter (docs/CHANNELS.md C8, Rust time/link/rate-limit helpers)."""
from __future__ import annotations

import json
from collections.abc import Callable, Iterator
from dataclasses import dataclass
from typing import Any
from urllib.parse import urlencode, urljoin, urlsplit

from lib.channels._rust_bridge import call as _rust
from lib.channels.model import GITHUB, ChannelError
from lib.channels.store import now_ms

API_VERSION = GITHUB['apiVersion']
DEFAULT_API_BASE_URL = GITHUB['defaultApiBaseUrl']
SECONDARY_RATE_LIMIT_WAIT_MS = int(GITHUB['secondaryRateLimitWaitS']) * 1000
_REDIRECT_STATUSES = frozenset({301, 302, 307, 308})


class GitHubError(ChannelError):
    """A GitHub refusal or transport failure. Messages never carry the token."""


class GitHubAuthError(GitHubError):
    def __init__(self, message: str = 'GitHub rejected the token (401)'):
        super().__init__('auth_failed', message)


class GitHubRateLimited(GitHubError):
    def __init__(self, resume_at_ms: int):
        super().__init__('rate_limited', 'GitHub rate limit reached')
        self.resume_at_ms = int(resume_at_ms)


class GitHubHTTPError(GitHubError):
    def __init__(self, status: int, message: str = ''):
        super().__init__(f'http_{status}', message or f'GitHub answered HTTP {status}')
        self.status = status


class GitHubUnavailable(GitHubError):
    def __init__(self, detail: str):
        super().__init__('unavailable', f'GitHub is unreachable ({detail})')


@dataclass(frozen=True)
class GitHubResponse:
    status: int
    headers: dict[str, str]
    body: bytes
    url: str

    def json(self) -> Any:
        return json.loads(self.body.decode('utf-8')) if self.body else None

    def header(self, name: str) -> str:
        return str(self.headers.get(name.lower()) or '')

    @property
    def etag(self) -> str:
        return self.header('etag')

    @property
    def last_modified(self) -> str:
        return self.header('last-modified')

    @property
    def poll_interval_s(self) -> int | None:
        value = self.header('x-poll-interval')
        return int(value) if value.isdigit() else None

    @property
    def date_ms(self) -> int | None:
        return http_date_ms(self.header('date'))

    def link(self, rel: str) -> str:
        return _rust('channels.github.parse_link_rel', {'header': self.header('link'), 'rel': rel})['url']

    def message(self) -> str:
        try:
            value = self.json()
        except ValueError:
            return ''
        return str(value.get('message') or '') if isinstance(value, dict) else ''


Transport = Callable[[str, str, dict[str, str], 'bytes | None'], GitHubResponse]


def http_transport(method: str, url: str, headers: dict[str, str], body: bytes | None) -> GitHubResponse:
    from lib.http_transport.client import http_request
    response = http_request(method, url, headers=headers, data=body, allow_redirects=False)
    try:
        return GitHubResponse(response.status_code,
                              {key.lower(): value for key, value in response.headers.items()},
                              response.content, url)
    finally:
        response.close()


def iso_seconds(ms: int) -> str:
    return _rust('channels.github.iso_seconds', {'ms': int(ms)})['iso']


def parse_time_ms(value: Any) -> int | None:
    if not isinstance(value, str) or not value:
        return None
    return _rust('channels.github.parse_time_ms', {'value': value})['ms']


def http_date_ms(value: str) -> int | None:
    if not value:
        return None
    return _rust('channels.github.http_date_ms', {'value': value})['ms']


def rate_limit_resume_ms(response: GitHubResponse, now: int) -> int | None:
    return _rust('channels.github.rate_limit_resume_ms', {
        'status': response.status,
        'retry_after': response.header('retry-after'),
        'remaining': response.header('x-ratelimit-remaining'),
        'reset': response.header('x-ratelimit-reset'),
        'date_ms': response.date_ms,
        'message': response.message() if response.status in (403, 429) else '',
        'now': int(now),
    })['resume_ms']


def _origin(url: str) -> tuple[str, str]:
    parts = urlsplit(url)
    return parts.scheme.lower(), parts.netloc.lower()


class GitHubClient:
    def __init__(self, base_url: str, token: Callable[[], str], *,
                 transport: Transport | None = None, clock: Callable[[], int] = now_ms):
        self.base_url = base_url.rstrip('/')
        self._origin = _origin(self.base_url)
        self._token = token
        self._transport = transport or http_transport
        self._clock = clock

    def request(self, method: str, path: str, *, params: dict[str, Any] | None = None,
                payload: dict[str, Any] | None = None, etag: str = '', if_modified_since: str = '',
                allow_missing: bool = False) -> GitHubResponse:
        url = path if path.startswith(('https://', 'http://')) else self.base_url + path
        if params:
            url += ('&' if '?' in url else '?') + urlencode(params)
        if _origin(url) != self._origin:
            raise GitHubHTTPError(0, 'Refusing to send the GitHub token to another origin')
        headers = {'Accept': 'application/vnd.github+json', 'X-GitHub-Api-Version': API_VERSION,
                   'Authorization': f'Bearer {self._token()}'}
        if etag:
            headers['If-None-Match'] = etag
        if if_modified_since:
            headers['If-Modified-Since'] = if_modified_since
        body = None
        if payload is not None:
            body = json.dumps(payload, ensure_ascii=False).encode('utf-8')
            headers['Content-Type'] = 'application/json'
        from requests.models import DEFAULT_REDIRECT_LIMIT
        for _ in range(DEFAULT_REDIRECT_LIMIT + 1):
            try:
                response = self._transport(method, url, headers, body)
            except GitHubError:
                raise
            except Exception as error:
                raise GitHubUnavailable(type(error).__name__) from None
            location = response.header('location')
            if response.status in _REDIRECT_STATUSES and location:
                url = urljoin(url, location)
                if _origin(url) != self._origin:
                    raise GitHubHTTPError(response.status, 'GitHub redirected to another origin')
                continue
            return self._checked(response, allow_missing)
        raise GitHubHTTPError(0, 'GitHub redirected too many times')

    def _checked(self, response: GitHubResponse, allow_missing: bool) -> GitHubResponse:
        if response.status in (200, 201, 204, 304):
            return response
        if response.status == 401:
            raise GitHubAuthError()
        resume = rate_limit_resume_ms(response, self._clock())
        if resume is not None:
            raise GitHubRateLimited(resume)
        if allow_missing and response.status in (404, 410):
            return response
        raise GitHubHTTPError(response.status, response.message())

    def get(self, path: str, **kwargs: Any) -> GitHubResponse:
        return self.request('GET', path, **kwargs)

    def pages(self, path: str, params: dict[str, Any], *, etag: str = '',
              if_modified_since: str = '', allow_missing: bool = False) -> Iterator[GitHubResponse]:
        response = self.request('GET', path, params=params, etag=etag,
                                if_modified_since=if_modified_since, allow_missing=allow_missing)
        yield response
        while response.status == 200 and response.link('next'):
            response = self.request('GET', response.link('next'))
            yield response


__all__ = ['API_VERSION', 'DEFAULT_API_BASE_URL', 'GitHubAuthError', 'GitHubClient', 'GitHubError',
           'GitHubHTTPError', 'GitHubRateLimited', 'GitHubResponse', 'GitHubUnavailable',
           'http_date_ms', 'http_transport', 'iso_seconds', 'parse_time_ms', 'rate_limit_resume_ms']
