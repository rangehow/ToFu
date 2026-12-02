"""Prompt-cache affinity: one lineage identity, provider-declared carriers (Rust-backed)."""
from __future__ import annotations

import uuid
from collections.abc import Mapping

from lib.llm._rust_bridge import call as _rust_call

CACHE_AFFINITY_SCOPE_KEY = '_cache_affinity_scope'

CACHE_AFFINITY_HEADER_CARRIERS = {
    'cache_affinity_mt_session_id': 'Mt-Session-Id',
    'cache_affinity_opencode_session': 'x-opencode-session',
}

CACHE_DOMAIN_CARRIERS = frozenset({'mt-session-id'})


def affinity_selects_cache_domain(evidence: str) -> bool:
    """Whether ``cache_affinity_evidence`` names a domain-selecting carrier."""
    return bool(_rust_call("wire_affinity_selects_cache_domain", {"evidence": evidence or ""}))


def cache_affinity_key(body: Mapping) -> str:
    """Return the request lineage's stable key, or '' when it has no lineage."""
    scope = (body.get(CACHE_AFFINITY_SCOPE_KEY) or body.get('_conv_id')
             or body.get('_task_id') or '')
    if not scope:
        return ''
    return _rust_call("wire_cache_affinity_key_from_scope", {"scope": str(scope)})


def cache_affinity_headers(profile, *, protocol: str, oauth: str,
                           key: str) -> dict[str, str]:
    """Headers that carry *key* on a route whose profile declares a carrier."""
    if not key:
        return {}
    return _rust_call("wire_cache_affinity_headers", {
        "profile": profile if isinstance(profile, Mapping) else (None if profile is None else False),
        "protocol": protocol,
        "oauth": oauth,
        "key": key,
    })


def merge_cache_affinity_headers(headers: dict, profile, *, protocol: str,
                                 oauth: str, key: str) -> None:
    """Add the route's declared carriers to the outbound *headers* in place."""
    present = {str(name).lower() for name in headers}
    for name, value in cache_affinity_headers(
            profile, protocol=protocol, oauth=oauth, key=key).items():
        if name.lower() not in present:
            headers[name] = value


def probe_affinity_headers(profile, *, protocol: str, oauth: str = '') -> dict:
    """Carrier headers for one diagnostic request, or ``{}``."""
    return cache_affinity_headers(profile, protocol=protocol, oauth=oauth,
                                  key=str(uuid.uuid4()))


def affinity_lineage_digest(key: str) -> str:
    """Short non-identifying digest of a lineage's carrier value."""
    if not key:
        return ''
    return _rust_call("wire_affinity_lineage_digest", {"key": key})


def cache_affinity_evidence(key: str, headers: Mapping,
                            body: Mapping) -> str:
    """Name the wire slots that carried *key*, plus a short key digest."""
    if not key:
        return ''
    pck = body.get('prompt_cache_key')
    return _rust_call("wire_cache_affinity_evidence", {
        "key": key,
        "headers": headers,
        "prompt_cache_key": pck if isinstance(pck, str) else None,
    })
