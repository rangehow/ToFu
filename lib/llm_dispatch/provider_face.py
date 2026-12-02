"""lib/llm_dispatch/provider_face.py — account/face separation (Rust-backed)."""

from __future__ import annotations

from dataclasses import dataclass, field
import os

from lib.llm_dispatch import _rust_bridge as _bridge
from lib.log import get_logger

logger = get_logger(__name__)

__all__ = [
    'FaceResolution',
    'resolve_face',
    'dual_face_hosts',
    'merge_duplicate_account_faces',
    'account_namespace_map',
    'provider_faces',
    'DEFAULT_FACE',
]

DEFAULT_FACE = 'default'

_TEMPLATE_DIR = os.path.join(
    os.path.dirname(os.path.dirname(os.path.dirname(os.path.abspath(__file__)))),
    'static', 'provider_templates')

_DUAL_FACE_HOSTS: set | None = None


@dataclass(frozen=True)
class FaceResolution:
    ok: bool
    base_url: str = ''
    protocol: str = ''
    face_name: str = DEFAULT_FACE
    forced: bool = False
    error: str = ''
    responses_profile: str = ''
    extra_headers: dict = field(default_factory=dict)


def _host(url: str) -> str:
    return str(_bridge.call('url_hostname', {'url': str(url or '')}))


def provider_faces(provider: dict) -> dict:
    return dict(_bridge.call('face_provider_faces', {
        'provider': provider if isinstance(provider, dict) else {},
    }))


def _anthropic_face(faces: dict) -> str:
    return str(_bridge.call('face_anthropic_face', {
        'faces': faces if isinstance(faces, dict) else {},
    }))


def dual_face_hosts(refresh: bool = False) -> set:
    global _DUAL_FACE_HOSTS
    if _DUAL_FACE_HOSTS is not None and not refresh:
        return set(_DUAL_FACE_HOSTS)
    try:
        from lib.provider.provider_template_recipes import load_provider_templates
        templates = load_provider_templates()
    except Exception as e:
        logger.warning('[Face] template catalog unavailable (%s) — dual-face '
                       'host set is empty, Claude fail-loud disabled', e)
        _DUAL_FACE_HOSTS = set()
        return set()
    hosts = set(_bridge.call('face_discover_dual_hosts', {'templates': list(templates or ())}))
    _DUAL_FACE_HOSTS = hosts
    logger.info('[Face] discovered %d dual-face gateway host(s): %s',
                len(hosts), sorted(hosts) or '—')
    return set(hosts)


def resolve_face(provider: dict, model_entry: dict,
                 dual_face_hosts: set | None = None,
                 wire_id: str = '') -> FaceResolution:
    from lib.llm_dispatch.model_entry import routing_group
    from lib.model_info._family import is_claude

    provider = provider if isinstance(provider, dict) else {}
    model_entry = model_entry if isinstance(model_entry, dict) else {}
    model_id = (model_entry.get('model_id') or '').strip()
    group = routing_group(model_entry) or ({model_id} if model_id else set())
    is_claude_entry = any(is_claude(mid) for mid in group)
    known = (dual_face_hosts if dual_face_hosts is not None
             else globals()['dual_face_hosts']()) if is_claude_entry else set()

    res = _bridge.call('face_resolve', {
        'provider': provider,
        'model_entry': model_entry,
        'dual_face_hosts': sorted(known),
        'wire_id': str(wire_id or ''),
        'is_claude_entry': is_claude_entry,
    })
    return FaceResolution(
        ok=bool(res.get('ok')),
        base_url=str(res.get('base_url') or ''),
        protocol=str(res.get('protocol') or ''),
        face_name=str(res.get('face_name') or DEFAULT_FACE),
        forced=bool(res.get('forced')),
        error=str(res.get('error') or ''),
        responses_profile=str(res.get('responses_profile') or ''),
        extra_headers=dict(res.get('extra_headers') or {}),
    )


def account_namespace_map(providers: list) -> dict:
    if not isinstance(providers, list):
        return {}
    return dict(_bridge.call('face_account_namespace_map', {'providers': providers}))


def merge_duplicate_account_faces(providers: list) -> bool:
    if not isinstance(providers, list) or len(providers) < 2:
        return False
    res = _bridge.call('face_merge_duplicate_accounts', {'providers': providers})
    if not res.get('changed'):
        return False
    merged = res.get('providers') or []
    by_id = {
        p.get('id'): p
        for p in providers
        if isinstance(p, dict) and p.get('id')
    }
    survivors = []
    for row in merged:
        if isinstance(row, dict) and row.get('id') in by_id:
            orig = by_id.pop(row['id'])
            orig.clear()
            orig.update(row)
            survivors.append(orig)
        else:
            survivors.append(row)
    providers[:] = survivors
    logger.info('[Face] merged %d duplicate account face card(s) into their '
                'primary provider', int(res.get('dropped') or 0))
    return True
