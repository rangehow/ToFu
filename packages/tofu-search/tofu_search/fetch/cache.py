"""Fetch-cache admission, provenance and existing bounded retention.

Only guarded anonymous HTTP sends can certify a shared cache entry. A scoped
capture joins the adapter's actual sends to Requests' complete redirect
history; readers and browser/credential providers cannot manufacture that
history merely by returning a string. The caller certifies each successful
response whose content contributed to the entry, including an alternate.

This is a cache boundary, not a request guard: every actual send still goes
through the existing per-hop URL and SSRF checks in fetch.utils.
"""
from contextlib import contextmanager
from contextvars import ContextVar
from dataclasses import dataclass, fields, replace
from email.utils import parsedate_to_datetime
import hashlib
import hmac
import json
import re
import threading
import time
from weakref import WeakKeyDictionary
from urllib.parse import urldefrag, urljoin, urlsplit

import requests
from urllib3.response import HTTPResponse

from tofu_search.config import get_config
from tofu_search.generated_url_blocklist import blocked_url
from tofu_search.log import get_logger

logger = get_logger(__name__)
_capture = ContextVar('fetch_cache_provenance', default=None)
_SEAL = object()
_secrets = WeakKeyDictionary()
_proofs = WeakKeyDictionary()
_proofs_lock = threading.Lock()


def current_blocked_url(url, cfg=None):
    """Apply the canonical ban matcher to call-bound and live process policy.

    The deployment list is mirrored into the package global config; a worker's
    captured call config may be older. Neither list may weaken the other.
    """
    if cfg is None:
        cfg = get_config()
    try:
        call_bans = cfg.skip_domains
        if (type(call_bans) not in (set, frozenset, list, tuple)
                or any(type(entry) is not str for entry in call_bans)):
            return 'policy_unavailable'
        from tofu_search import config as config_module
        with config_module._lock:
            deployment = config_module._global_config.skip_domains
            if (type(deployment) not in (set, frozenset, list, tuple)
                    or any(type(entry) is not str for entry in deployment)):
                return 'policy_unavailable'
            deployment = tuple(deployment)
        return blocked_url(url, call_bans) or blocked_url(url, deployment)
    except Exception:
        return 'policy_unavailable'


def _policy_identity(cfg=None):
    """Freeze every config field exactly; unsupported values safely miss.

    Callable ports are compared by object identity and retained strongly for
    the lifetime of the bounded entry, preventing object-id reuse. No custom
    equality, deepcopy or string conversion is run on config-owned objects.
    """
    if cfg is None:
        cfg = get_config()
    refs = []

    def freeze(value):
        if value is None or type(value) in (str, bool, int, float):
            return value
        if type(value) in (list, tuple):
            return [freeze(item) for item in value]
        if type(value) in (set, frozenset):
            items = [freeze(item) for item in value]
            return sorted(items, key=lambda item: json.dumps(item, sort_keys=True))
        if type(value) is dict and all(type(key) is str for key in value):
            return {key: freeze(item) for key, item in value.items()}
        if callable(value):
            refs.append(value)
            return {'callable_ref': len(refs) - 1}
        raise TypeError('unsupported policy identity')

    try:
        data = {field.name: freeze(getattr(cfg, field.name)) for field in fields(cfg)}
        from tofu_search import config as config_module
        with config_module._lock:
            deployment_bans = config_module._global_config.skip_domains
            if type(deployment_bans) not in (set, frozenset, list, tuple):
                return None
            data['_deployment_skip_domains'] = freeze(deployment_bans)
        encoded = json.dumps(data, sort_keys=True, separators=(',', ':'), allow_nan=False).encode()
        return hashlib.sha256(encoded).digest(), tuple(refs)
    except Exception:
        return None


def _same_policy(a, b):
    return (a is not None and b is not None and a[0] == b[0]
            and len(a[1]) == len(b[1]) and all(x is y for x, y in zip(a[1], b[1])))


def _wire_url(url):
    """Compare Requests-prepared destinations, not a second ban matcher."""
    if not isinstance(url, str) or not url:
        return None
    try:
        parsed = urlsplit(url)
        if parsed.scheme.lower() not in ('http', 'https') or not parsed.hostname:
            return None
        if parsed.username is not None or parsed.password is not None:
            return None
        return urldefrag(requests.Request('GET', url).prepare().url).url
    except Exception:
        return None


def _directives(response):
    """Parse HTTP quoted directive values without treating them as flags."""
    return {key.lower(): value for key, value in requests.utils.parse_dict_header(
        response.headers.get('Cache-Control', '')).items()}


def _valid_head_range(response, request, wire_bytes):
    """Accept only an explicit, coherent zero-based head byte range."""
    requested = re.fullmatch(r'bytes=0-(\d+)', request.headers.get('Range', ''), re.I)
    returned = re.fullmatch(r'bytes 0-(\d+)/(\d+)',
                            response.headers.get('Content-Range', ''), re.I)
    length = response.headers.get('Content-Length', '')
    if not requested or not returned or not length.isdigit():
        return False
    last, total = int(returned.group(1)), int(returned.group(2))
    return (last <= int(requested.group(1)) and total > last
            and int(length) == last + 1 and wire_bytes == int(length))


def _complete_body(response, observed_bytes, *, raw_position, consumed_at_send):
    """Return (proven complete, encoded byte count) for the consumed response.

    Requests yields decoded bytes. Content-Length and Content-Range instead
    count the encoded representation, so a compressed response also needs a
    known urllib3 decoder at EOF. Opaque decoders and close-delimited bodies
    are readable but do not certify a reusable entry.
    """
    if response._content_consumed is not True:
        return False, None
    length = response.headers.get('Content-Length')
    if length is not None:
        if not isinstance(length, str) or not re.fullmatch(r'[0-9]+', length):
            return False, None
        length = int(length)
    transfer = response.headers.get('Transfer-Encoding', '').strip().lower()
    # urllib3 permits EOF before the final trailer terminator and does not
    # expose which ending occurred. Its chunk counter also excludes framing.
    # Close-delimited and chunked bodies therefore remain readable but cannot
    # currently certify complete cache entries, even when they look normal.
    if transfer or length is None:
        return False, None
    raw = response.raw
    if observed_bytes is None and isinstance(response._content, bytes):
        observed_bytes = len(response._content)
    if type(observed_bytes) is not int or observed_bytes < 0:
        return False, None
    encoding = response.headers.get('Content-Encoding', '').strip().lower()
    if encoding in ('', 'identity'):
        return observed_bytes == length, observed_bytes
    if (encoding not in ('gzip', 'deflate') or type(raw) is not HTTPResponse
            or type(raw_position) is not int or raw_position != 0
            or consumed_at_send is not False):
        return False, None
    if (raw.headers.get('Content-Encoding', '').strip().lower() != encoding
            or raw.headers.get('Content-Length') != response.headers.get('Content-Length')):
        return False, None
    # These decoder details are deliberately optional cache evidence. If a
    # supported urllib3 release changes them, certify() catches the failure and
    # skips reuse without breaking package import or the live fetch result.
    from urllib3.response import DeflateDecoder, GzipDecoder
    decoder = raw._decoder
    expected_type = GzipDecoder if encoding == 'gzip' else DeflateDecoder
    if (type(decoder) is not expected_type or not decoder._obj.eof
            or decoder._obj.unused_data or decoder.has_unconsumed_tail):
        return False, None
    # tell() counts encoded representation bytes for non-chunked reads.
    # Never compare decoded bytes with an encoded Content-Length.
    wire_bytes = raw.tell()
    return type(wire_bytes) is int and wire_bytes == length, wire_bytes


def _freshness(response, received_at):
    """Return (admitted, expiry) under the origin's stated HTTP freshness."""
    directives = _directives(response)
    if set(directives) & {'private', 'no-store', 'no-cache'}:
        return False, None
    if 'Set-Cookie' in response.headers or 'Vary' in response.headers:
        return False, None
    try:
        age = response.headers.get('Age', '0')
        if not age.isdigit():
            return False, None
        age = int(age)
        date = response.headers.get('Date')
        date = parsedate_to_datetime(date).timestamp() if date else received_at
        age = max(age, received_at - date, 0)
        max_age = directives.get('s-maxage', directives.get('max-age'))
        if 's-maxage' in directives or 'max-age' in directives:
            if not isinstance(max_age, str) or not max_age.isdigit():
                return False, None
            expiry = received_at + int(max_age) - age
        elif response.headers.get('Expires'):
            expiry = received_at + parsedate_to_datetime(
                response.headers['Expires']).timestamp() - date - age
        elif 'must-revalidate' in directives or 'proxy-revalidate' in directives:
            return False, None
        else:
            expiry = None
        return expiry is None or expiry > received_at, expiry
    except (OverflowError, TypeError, ValueError):
        return False, None


@dataclass(frozen=True)
class _ProofData:
    request_url: str
    rewrite_url: str
    source_urls: tuple
    kind: str
    policy: tuple
    capture_id: object
    valid_until: float | None = None
    content_digest: bytes | None = None


class FetchCacheProvenance:
    """Identity-only certificate: copying fields cannot manufacture evidence."""
    __slots__ = ('__weakref__',)

    def __init__(self, seal=None):
        if seal is not _SEAL:
            raise TypeError('fetch provenance is minted by an observed capture')


def _mint_proof(data):
    proof = FetchCacheProvenance(_SEAL)
    with _proofs_lock:
        _proofs[proof] = data
    return proof


def _proof_data(proof):
    if not isinstance(proof, FetchCacheProvenance):
        return None
    with _proofs_lock:
        return _proofs.get(proof)


@dataclass(frozen=True)
class _Send:
    request: object
    response: object
    url: str
    headers: tuple
    response_url: str
    response_status: int
    response_headers: tuple
    raw: object
    raw_position: int | None
    consumed_at_send: bool
    method: str
    body: object
    received_at: float


class FetchCacheCapture:
    def __init__(self, request_url, rewrite_url, kind):
        self.request_url = request_url
        self.rewrite_url = rewrite_url
        self.kind = kind
        self.policy = _policy_identity()
        self._id = object()
        self._secret = hmac.digest(
            b'tofu-fetch-cache-capture', repr(self._id).encode(), 'sha256')
        self._sends = []
        self._open = True

    def _finish(self, request, response, url, headers, method, body):
        if self._open and isinstance(response, requests.Response):
            raw = response.raw
            try:
                position = raw.tell() if type(raw) is HTTPResponse else None
            except Exception:
                position = None
            self._sends.append(_Send(request, response, url, headers, response.url,
                                     response.status_code, tuple(sorted(response.headers.items())),
                                     raw, position, response._content_consumed,
                                     method, body, time.time()))

    def certify(self, response, *, start_url=None, kind=None, observed_bytes=None):
        """Fail closed if an unusual response cannot establish provenance."""
        try:
            return self._certify(response, start_url=start_url, kind=kind,
                                 observed_bytes=observed_bytes)
        except Exception:
            return None

    def _certify(self, response, *, start_url=None, kind=None, observed_bytes=None):
        """Certify one response/history against this scope's actual sends.

        ``start_url`` names the alternate for a second contributing request;
        it defaults to the rewritten document URL. The last response must
        explicitly permit shared caching. No response from a credentialed,
        browser, reader, partial-page or unobserved transport is admitted.
        """
        kind = kind or self.kind
        if (not self._open or _capture.get() is not self or self.kind not in ('page', 'head')
                or kind not in (self.kind, 'head')
                or not _same_policy(self.policy, _policy_identity())):
            return None
        if not _wire_url(self.request_url) or not _wire_url(self.rewrite_url):
            return None
        start_url = start_url or self.rewrite_url
        if not isinstance(response, requests.Response) or not _wire_url(start_url):
            return None
        history = response.history
        if not isinstance(history, (list, tuple)):
            return None
        chain = [*history, response]
        records = []
        for item in chain:
            candidates = [record for record in self._sends if record.response is item]
            if len(candidates) != 1:
                return None
            records.append(candidates[0])
        # A detached / reordered / incomplete response history is not proof.
        indices = [self._sends.index(record) for record in records]
        if indices != list(range(indices[0], indices[0] + len(indices))):
            return None
        if indices[0]:
            previous = self._sends[indices[0] - 1]
            location = next((value for name, value in previous.response_headers
                             if name.lower() == 'location'), None)
            if (previous.response_status in (301, 302, 303, 307, 308) and location
                    and _wire_url(urljoin(previous.response_url, location)) == _wire_url(records[0].url)):
                return None
        if _wire_url(start_url) != _wire_url(records[0].url):
            return None
        # Only the final representation contributes content. Redirect bodies
        # are not extracted, but every hop remains checked for source/policy.
        last = records[-1]
        complete, wire_bytes = _complete_body(
            response, observed_bytes, raw_position=last.raw_position,
            consumed_at_send=last.consumed_at_send)
        if not complete or last.raw is not response.raw:
            return None
        urls = []
        expiries = []
        for index, (item, record) in enumerate(zip(chain, records)):
            if (not isinstance(item, requests.Response) or item.request is not record.request
                    or _wire_url(record.url) != _wire_url(item.url)
                    or _wire_url(record.url) != _wire_url(record.request.url)
                    or _wire_url(record.response_url) != _wire_url(item.url)
                    or record.response_status != item.status_code
                    or tuple(sorted(item.headers.items())) != record.response_headers
                    or not _wire_url(record.url)):
                return None
            if (record.method != 'GET' or record.body is not None
                    or record.request.method != record.method or record.request.body != record.body
                    or tuple(sorted(record.request.headers.items())) != record.headers):
                return None
            names = {str(name).lower() for name, _value in record.headers}
            safe_headers = {'user-agent', 'accept', 'accept-language', 'accept-encoding', 'connection'}
            if kind == 'head':
                safe_headers.add('range')
            if names - safe_headers:
                return None
            allowed, expiry = _freshness(item, record.received_at)
            if not allowed:
                return None
            if expiry is not None:
                expiries.append(expiry)
            # A coherent 206 may represent only the explicitly requested
            # head, never a complete page or a different byte interval.
            head_range = (kind == 'head' and index == len(chain) - 1
                          and item.status_code == 206
                          and _valid_head_range(item, record.request, wire_bytes))
            if 'Content-Range' in item.headers and not head_range:
                return None
            urls.append(record.url)
            if index < len(chain) - 1:
                location = item.headers.get('Location')
                if (item.status_code not in (301, 302, 303, 307, 308) or not location
                        or _wire_url(urljoin(item.url, location)) != _wire_url(records[index + 1].url)):
                    return None
            elif item.status_code != 200 and not head_range:
                return None
        directives = _directives(response)
        if 'public' not in directives or directives['public'] is not None:
            return None
        return self._mint(_ProofData(self.request_url, self.rewrite_url, tuple(urls),
                                     kind, self.policy, self._id,
                                     min(expiries) if expiries else None))

    def _mint(self, data):
        proof = _mint_proof(data)
        with _proofs_lock:
            _secrets[proof] = self._secret
        return proof

    def combine(self, *proofs):
        """Join independently certified document and alternate chains."""
        if not self._open or _capture.get() is not self or not proofs or any(not self._owns(proof) for proof in proofs):
            return None
        with _proofs_lock:
            parts = [_secrets.get(proof) for proof in proofs]
        if (any(part is None for part in parts)
                or not hmac.compare_digest(self._secret, parts[0])
                or not all(hmac.compare_digest(parts[0], part) for part in parts)):
            return None
        data = [_proof_data(proof) for proof in proofs]
        urls = tuple(url for item in data for url in item.source_urls)
        expiries = [item.valid_until for item in data if item.valid_until is not None]
        return self._mint(_ProofData(self.request_url, self.rewrite_url, urls,
                                     self.kind, self.policy, self._id,
                                     min(expiries) if expiries else None))

    def bind_result(self, proof, content):
        """Bind one admitted extracted text to the observed source proof.

        The source extractor is responsible for deriving this text from the
        proved response(s); subsequent cache writes cannot substitute another
        result, even in the same capture.
        """
        data = _proof_data(proof)
        if (not self._open or _capture.get() is not self or not self._owns(proof)
                or not isinstance(content, str) or not content):
            return None
        return self._mint(replace(data, content_digest=hashlib.sha256(
            content.encode('utf-8', errors='surrogatepass')).digest()))

    def _owns(self, proof):
        data = _proof_data(proof)
        return (data is not None and data.capture_id is self._id
                and data.kind in (self.kind, 'head')
                and _same_policy(data.policy, self.policy))


@contextmanager
def capture_fetch_cache(request_url, rewrite_url, *, kind='page'):
    """Scope guarded sends for one page/head and its declared alternate."""
    capture = FetchCacheCapture(request_url, rewrite_url, kind)
    token = _capture.set(capture)
    try:
        yield capture
    finally:
        capture._open = False
        capture._sends.clear()
        _capture.reset(token)


def begin_cache_send(request):
    """Snapshot one authorized prepared request just before the transport."""
    capture = _capture.get()
    if capture is None or not capture._open:
        return None
    return (capture, request, request.url, tuple(sorted(request.headers.items())),
            request.method, request.body)


def finish_cache_send(ticket, response):
    if ticket is not None:
        capture, request, url, headers, method, body = ticket
        capture._finish(request, response, url, headers, method, body)


@dataclass(frozen=True)
class _Entry:
    content: str
    expires: float
    provenance: FetchCacheProvenance
    diagnostics: tuple


def _key_url(key):
    if isinstance(key, str):
        return key
    if isinstance(key, tuple) and key and isinstance(key[0], str):
        return key[0]
    return None


def _admitted(proof, key, request_url, kind):
    cfg = get_config()
    data = _proof_data(proof)
    if (data is None or data.kind != kind or not data.source_urls
            or _wire_url(data.source_urls[0]) != _wire_url(data.rewrite_url)
            or _wire_url(_key_url(key)) != _wire_url(data.rewrite_url)
            or not _same_policy(data.policy, _policy_identity(cfg))):
        return False
    urls = (request_url, data.request_url, data.rewrite_url, *data.source_urls)
    if any(not _wire_url(url) for url in urls):
        return False
    # Any query can itself be a revocable bearer capability, regardless of
    # its parameter names or an origin's public cache header. The request is
    # still fetched normally; only process-shared result reuse is refused.
    if any(urlsplit(url).query for url in urls):
        return False
    return not any(current_blocked_url(url, cfg) for url in urls)


class _FetchCache:
    """The existing TTL/capacity cache, with certified public entries only."""
    def __init__(self, ttl=600, max_size=200, name='fetch'):
        self._data, self._lock = {}, threading.Lock()
        self._ttl, self._max, self._name = ttl, max_size, name
        self._hits = self._misses = self._ttl_expirations = 0
        self._capacity_evictions = self._puts = 0

    def get(self, url, *, request_url=None, kind='page', diagnostics=None):
        request_url = request_url or _key_url(url)
        with self._lock:
            entry = self._data.get(url)
            if isinstance(entry, _Entry) and entry.expires <= time.time():
                self._ttl_expirations += 1
                self._data.pop(url, None)
                entry = None
        # Never execute configuration or policy code while holding the cache
        # lock: even a host-supplied policy value must not deadlock this cache.
        allowed = isinstance(entry, _Entry) and _admitted(entry.provenance, url, request_url, kind)
        with self._lock:
            if (allowed and self._data.get(url) is entry and entry.expires > time.time()):
                self._hits += 1
                if diagnostics is not None:
                    diagnostics.update(dict(entry.diagnostics))
                return entry.content
            # Old, superseded or otherwise unverifiable entries are misses.
            self._misses += 1
            return None

    def put(self, url, content, *, provenance=None, diagnostics=None):
        proof = _proof_data(provenance)
        capture = _capture.get()
        if (not isinstance(content, str) or not content or proof is None or capture is None
                or not capture._open or capture._id is not proof.capture_id
                or proof.content_digest is None
                or not hmac.compare_digest(proof.content_digest, hashlib.sha256(
                    content.encode('utf-8', errors='surrogatepass')).digest())
                or not _admitted(provenance, url, proof.request_url, proof.kind)):
            return
        # Only PDF's existing budget-specific key can retain a partial
        # extraction, and its partial status must survive every cache hit.
        partial = bool((diagnostics or {}).get('truncated')
                       or content.endswith('\n[…truncated]')
                       or re.search(r'\[\.\.\.truncated at [^\]]+\]\s*$', content))
        pdf_budget = (isinstance(url, tuple) and len(url) == 3 and url[1] == 'pdf')
        if partial and not pdf_budget:
            return
        retained_values = {key: diagnostics[key] for key in ('strategy', 'alternate_url')
                           if diagnostics is not None and key in diagnostics}
        if partial:
            retained_values['truncated'] = True
        retained = tuple(retained_values.items())
        expiry_at = time.time() + self._ttl
        if proof.valid_until is not None:
            expiry_at = min(expiry_at, proof.valid_until)
        if expiry_at <= time.time():
            return
        with self._lock:
            self._puts += 1
            if len(self._data) >= self._max:
                def expiry(key):
                    entry = self._data[key]
                    return entry.expires if isinstance(entry, _Entry) else 0
                self._data.pop(min(self._data, key=expiry), None)
                self._capacity_evictions += 1
            self._data[url] = _Entry(content, expiry_at, provenance, retained)

    @property
    def size(self):
        with self._lock:
            return len(self._data)

    @property
    def stats(self):
        with self._lock:
            total = self._hits + self._misses
            return {'name': self._name, 'size': len(self._data), 'max_size': self._max,
                    'ttl': self._ttl, 'hits': self._hits, 'misses': self._misses,
                    'hit_rate_pct': round(self._hits / max(total, 1) * 100),
                    'ttl_expirations': self._ttl_expirations,
                    'capacity_evictions': self._capacity_evictions, 'puts': self._puts}
