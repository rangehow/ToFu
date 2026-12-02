"""Fetch-cache admission, provenance and bounded retention (protocol checks in Rust)."""
from contextlib import contextmanager
from contextvars import ContextVar
from dataclasses import dataclass, fields, replace
import hashlib
import hmac
import json
import threading
import time
from weakref import WeakKeyDictionary
from urllib.parse import urldefrag, urljoin, urlsplit

import requests
from urllib3.response import HTTPResponse

from tofu_search._rust_bridge import bridge as _rb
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
    """Apply the canonical ban matcher to call-bound and live process policy."""
    if cfg is None:
        cfg = get_config()
    try:
        call_bans = cfg.skip_domains
        if type(call_bans) not in (set, frozenset, list, tuple) or any(type(e) is not str for e in call_bans):
            return 'policy_unavailable'
        from tofu_search import config as config_module
        with config_module._lock:
            deployment = config_module._global_config.skip_domains
            if type(deployment) not in (set, frozenset, list, tuple) or any(type(e) is not str for e in deployment):
                return 'policy_unavailable'
            deployment = tuple(deployment)
        return blocked_url(url, call_bans) or blocked_url(url, deployment)
    except Exception:
        return 'policy_unavailable'


def _policy_identity(cfg=None):
    if cfg is None:
        cfg = get_config()
    refs = []

    def freeze(value):
        if value is None or type(value) in (str, bool, int, float):
            return value
        if type(value) in (list, tuple):
            return [freeze(item) for item in value]
        if type(value) in (set, frozenset):
            return sorted((freeze(i) for i in value), key=lambda i: json.dumps(i, sort_keys=True))
        if type(value) is dict and all(type(k) is str for k in value):
            return {k: freeze(v) for k, v in value.items()}
        if callable(value):
            refs.append(value)
            return {'callable_ref': len(refs) - 1}
        raise TypeError('unsupported policy identity')

    try:
        data = {f.name: freeze(getattr(cfg, f.name)) for f in fields(cfg)}
        from tofu_search import config as config_module
        with config_module._lock:
            dep = config_module._global_config.skip_domains
            if type(dep) not in (set, frozenset, list, tuple):
                return None
            data['_deployment_skip_domains'] = freeze(dep)
        encoded = json.dumps(data, sort_keys=True, separators=(',', ':'), allow_nan=False).encode()
        return hashlib.sha256(encoded).digest(), tuple(refs)
    except Exception:
        return None


def _same_policy(a, b):
    return (a is not None and b is not None and a[0] == b[0]
            and len(a[1]) == len(b[1]) and all(x is y for x, y in zip(a[1], b[1])))


def _wire_url(url):
    if not isinstance(url, str) or not url:
        return None
    try:
        p = urlsplit(url)
        if p.scheme.lower() not in ('http', 'https') or not p.hostname or p.username is not None or p.password is not None:
            return None
        return urldefrag(requests.Request('GET', url).prepare().url).url
    except Exception:
        return None


def _directives(response):
    return _rb.call('readers', {'action': 'parse_cache_control', 'header': response.headers.get('Cache-Control', '') or ''})


def _valid_head_range(response, request, wire_bytes):
    return bool(_rb.call('readers', {
        'action': 'valid_head_range',
        'range': request.headers.get('Range', '') or '',
        'content_range': response.headers.get('Content-Range', '') or '',
        'content_length': response.headers.get('Content-Length', '') or '',
        'wire_bytes': int(wire_bytes) if isinstance(wire_bytes, int) else -1,
    }))


def _complete_body(response, observed_bytes, *, raw_position, consumed_at_send):
    if response._content_consumed is not True:
        return False, None
    length = response.headers.get('Content-Length')
    if not isinstance(length, str) or not length.isascii() or not length.isdigit():
        return False, None
    length = int(length)
    if response.headers.get('Transfer-Encoding', '').strip().lower():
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
            or type(raw_position) is not int or raw_position != 0 or consumed_at_send is not False):
        return False, None
    if (raw.headers.get('Content-Encoding', '').strip().lower() != encoding
            or raw.headers.get('Content-Length') != response.headers.get('Content-Length')):
        return False, None
    from urllib3.response import DeflateDecoder, GzipDecoder
    decoder = raw._decoder
    expected_type = GzipDecoder if encoding == 'gzip' else DeflateDecoder
    if (type(decoder) is not expected_type or not decoder._obj.eof
            or decoder._obj.unused_data or decoder.has_unconsumed_tail):
        return False, None
    wire_bytes = raw.tell()
    return type(wire_bytes) is int and wire_bytes == length, wire_bytes


def _freshness(response, received_at):
    payload = {
        'action': 'evaluate_http_freshness',
        'cache_control': response.headers.get('Cache-Control', '') or '',
        'has_set_cookie': 'Set-Cookie' in response.headers,
        'has_vary': 'Vary' in response.headers,
        'received_at': float(received_at),
    }
    if 'Age' in response.headers:
        payload['age'] = str(response.headers.get('Age'))
    if response.headers.get('Date'):
        payload['date'] = str(response.headers.get('Date'))
    if response.headers.get('Expires'):
        payload['expires'] = str(response.headers.get('Expires'))
    res = _rb.call('readers', payload)
    return bool(res.get('admitted')), res.get('expiry')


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
        self.request_url, self.rewrite_url, self.kind = request_url, rewrite_url, kind
        self.policy = _policy_identity()
        self._id = object()
        self._secret = hmac.digest(b'tofu-fetch-cache-capture', repr(self._id).encode(), 'sha256')
        self._sends, self._open = [], True

    def _finish(self, request, response, url, headers, method, body):
        if self._open and isinstance(response, requests.Response):
            raw = response.raw
            try:
                pos = raw.tell() if type(raw) is HTTPResponse else None
            except Exception:
                pos = None
            self._sends.append(_Send(
                request, response, url, headers, response.url, response.status_code,
                tuple(sorted(response.headers.items())), raw, pos, response._content_consumed,
                method, body, time.time()))

    def certify(self, response, *, start_url=None, kind=None, observed_bytes=None):
        try:
            return self._certify(response, start_url=start_url, kind=kind, observed_bytes=observed_bytes)
        except Exception:
            return None

    def _certify(self, response, *, start_url=None, kind=None, observed_bytes=None):
        kind = kind or self.kind
        if (not self._open or _capture.get() is not self or self.kind not in ('page', 'head')
                or kind not in (self.kind, 'head') or not _same_policy(self.policy, _policy_identity())):
            return None
        start_url = start_url or self.rewrite_url
        if not (_wire_url(self.request_url) and _wire_url(self.rewrite_url) and _wire_url(start_url)):
            return None
        if not isinstance(response, requests.Response) or not isinstance(response.history, (list, tuple)):
            return None
        chain = [*response.history, response]
        records = []
        for item in chain:
            matches = [r for r in self._sends if r.response is item]
            if len(matches) != 1:
                return None
            records.append(matches[0])
        indices = [self._sends.index(r) for r in records]
        if indices != list(range(indices[0], indices[0] + len(indices))):
            return None
        if indices[0]:
            prev = self._sends[indices[0] - 1]
            loc = next((v for k, v in prev.response_headers if k.lower() == 'location'), None)
            if (prev.response_status in (301, 302, 303, 307, 308) and loc
                    and _wire_url(urljoin(prev.response_url, loc)) == _wire_url(records[0].url)):
                return None
        if _wire_url(start_url) != _wire_url(records[0].url):
            return None
        last = records[-1]
        complete, wire_bytes = _complete_body(
            response, observed_bytes, raw_position=last.raw_position, consumed_at_send=last.consumed_at_send)
        if not complete or last.raw is not response.raw:
            return None
        hops = []
        for idx, (item, rec) in enumerate(zip(chain, records)):
            w_rec = _wire_url(rec.url)
            if (not isinstance(item, requests.Response) or item.request is not rec.request or not w_rec
                    or w_rec != _wire_url(item.url) or w_rec != _wire_url(rec.request.url)
                    or _wire_url(rec.response_url) != _wire_url(item.url)
                    or rec.response_status != item.status_code
                    or tuple(sorted(item.headers.items())) != rec.response_headers
                    or rec.method != 'GET' or rec.body is not None
                    or rec.request.method != rec.method or rec.request.body != rec.body
                    or tuple(sorted(rec.request.headers.items())) != rec.headers):
                return None
            hop = {
                'url': rec.url,
                'status': int(item.status_code),
                'request_headers': [[str(k), str(v)] for k, v in rec.headers],
                'cache_control': item.headers.get('Cache-Control', '') or '',
                'has_set_cookie': 'Set-Cookie' in item.headers,
                'has_vary': 'Vary' in item.headers,
                'received_at': float(rec.received_at),
                'has_content_range': 'Content-Range' in item.headers,
                'req_range': rec.request.headers.get('Range', '') or '',
                'resp_content_range': item.headers.get('Content-Range', '') or '',
                'resp_content_length': item.headers.get('Content-Length', '') or '',
            }
            if 'Age' in item.headers:
                hop['age'] = str(item.headers.get('Age'))
            if item.headers.get('Date'):
                hop['date'] = str(item.headers.get('Date'))
            if item.headers.get('Expires'):
                hop['expires'] = str(item.headers.get('Expires'))
            if idx + 1 < len(chain):
                loc = item.headers.get('Location') or ''
                hop['location'] = loc
                hop['expected_next_wire'] = _wire_url(urljoin(item.url, loc)) or '' if loc else ''
                hop['actual_next_wire'] = _wire_url(records[idx + 1].url) or ''
            hops.append(hop)
        verdict = _rb.call('fetch_ops', {
            'action': 'verify_cache_certify_chain', 'kind': kind,
            'wire_bytes': int(wire_bytes) if isinstance(wire_bytes, int) else -1, 'hops': hops,
        })
        if not verdict.get('ok'):
            return None
        return self._mint(_ProofData(
            self.request_url, self.rewrite_url, tuple(verdict['urls']),
            kind, self.policy, self._id, verdict.get('valid_until')))

    def _mint(self, data):
        proof = _mint_proof(data)
        with _proofs_lock:
            _secrets[proof] = self._secret
        return proof

    def combine(self, *proofs):
        if not self._open or _capture.get() is not self or not proofs or any(not self._owns(p) for p in proofs):
            return None
        with _proofs_lock:
            parts = [_secrets.get(p) for p in proofs]
        if (any(p is None for p in parts) or not hmac.compare_digest(self._secret, parts[0])
                or not all(hmac.compare_digest(parts[0], p) for p in parts)):
            return None
        data = [_proof_data(p) for p in proofs]
        urls = tuple(u for d in data for u in d.source_urls)
        expiries = [d.valid_until for d in data if d.valid_until is not None]
        return self._mint(_ProofData(
            self.request_url, self.rewrite_url, urls, self.kind, self.policy, self._id,
            min(expiries) if expiries else None))

    def bind_result(self, proof, content):
        data = _proof_data(proof)
        if not self._open or _capture.get() is not self or not self._owns(proof) or not isinstance(content, str) or not content:
            return None
        return self._mint(replace(data, content_digest=hashlib.sha256(
            content.encode('utf-8', errors='surrogatepass')).digest()))

    def _owns(self, proof):
        data = _proof_data(proof)
        return (data is not None and data.capture_id is self._id
                and data.kind in (self.kind, 'head') and _same_policy(data.policy, self.policy))


@contextmanager
def capture_fetch_cache(request_url, rewrite_url, *, kind='page'):
    capture = FetchCacheCapture(request_url, rewrite_url, kind)
    token = _capture.set(capture)
    try:
        yield capture
    finally:
        capture._open = False
        capture._sends.clear()
        _capture.reset(token)


def begin_cache_send(request):
    capture = _capture.get()
    if capture is None or not capture._open:
        return None
    return (capture, request, request.url, tuple(sorted(request.headers.items())), request.method, request.body)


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
    return key[0] if isinstance(key, tuple) and key and isinstance(key[0], str) else None


def _admitted(proof, key, request_url, kind):
    cfg = get_config()
    data = _proof_data(proof)
    if (data is None or data.kind != kind or not data.source_urls
            or _wire_url(data.source_urls[0]) != _wire_url(data.rewrite_url)
            or _wire_url(_key_url(key)) != _wire_url(data.rewrite_url)
            or not _same_policy(data.policy, _policy_identity(cfg))):
        return False
    urls = (request_url, data.request_url, data.rewrite_url, *data.source_urls)
    if any(not _wire_url(u) or urlsplit(u).query for u in urls):
        return False
    return not any(current_blocked_url(u, cfg) for u in urls)


class _FetchCache:
    def __init__(self, ttl=600, max_size=200, name='fetch'):
        self._data, self._lock = {}, threading.Lock()
        self._ttl, self._max, self._name = ttl, max_size, name
        self._hits = self._misses = self._ttl_expirations = self._capacity_evictions = self._puts = 0

    def get(self, url, *, request_url=None, kind='page', diagnostics=None):
        request_url = request_url or _key_url(url)
        with self._lock:
            entry = self._data.get(url)
            if isinstance(entry, _Entry) and entry.expires <= time.time():
                self._ttl_expirations += 1
                self._data.pop(url, None)
                entry = None
        allowed = isinstance(entry, _Entry) and _admitted(entry.provenance, url, request_url, kind)
        with self._lock:
            if allowed and self._data.get(url) is entry and entry.expires > time.time():
                self._hits += 1
                if diagnostics is not None:
                    diagnostics.update(dict(entry.diagnostics))
                return entry.content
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
        d = diagnostics or {}
        decision = _rb.call('fetch_ops', {
            'action': 'check_cache_put', 'content': content,
            'diag_truncated': bool(d.get('truncated')),
            'pdf_budget': isinstance(url, tuple) and len(url) == 3 and url[1] == 'pdf',
            'strategy': d.get('strategy'), 'alternate_url': d.get('alternate_url'),
            'now': time.time(), 'ttl': float(self._ttl), 'valid_until': proof.valid_until,
        })
        if not decision['admit']:
            return
        retained = tuple((k, v) for k, v in decision['retained'])
        with self._lock:
            self._puts += 1
            if len(self._data) >= self._max:
                self._data.pop(
                    min(self._data, key=lambda k: self._data[k].expires if isinstance(self._data[k], _Entry) else 0),
                    None)
                self._capacity_evictions += 1
            self._data[url] = _Entry(content, decision['expiry_at'], provenance, retained)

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
