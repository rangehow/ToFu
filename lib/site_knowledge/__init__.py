"""Owned rule facade and read-only access to unassigned legacy candidates."""
from __future__ import annotations

from copy import deepcopy
import os
import time

from lib.json_store import read_json
from lib.server_boot._tail_bridge import call as _tail_call, get_bridge as _tail_bridge
from lib.site_knowledge.repository import SiteKnowledgeRepository

_STORE_PATH = os.path.join('data', 'config', 'site_knowledge.json')


def get_knowledge(domain: str, operation: str = 'search', *,
                  repository: SiteKnowledgeRepository | None = None) -> dict | None:
    if repository is None:
        return None
    revision = repository.read(domain, operation)
    entry = revision.entry
    return {**entry, 'version': revision.version} if entry is not None else None


def pin_knowledge(domain: str, *, repository: SiteKnowledgeRepository,
                  expected_version: int, extractor_js: str, wait_selector: str = '',
                  scrolls: int = 2, verified_by: str = 'site-doctor',
                  evidence: dict | None = None, notes: str = '',
                  operation: str = 'search', access: str = 'read') -> dict:
    entry = {'extractor_js': extractor_js, 'wait_selector': wait_selector,
             'scrolls': scrolls, 'verified_at': time.time(), 'verified_by': verified_by,
             'evidence': deepcopy(evidence or {}), 'notes': notes, 'access': access}
    revision = repository.publish(domain, entry, expected_version=expected_version,
                                   operation=operation)
    return {**revision.entry, 'version': revision.version}


def clear_knowledge(domain: str, *, repository: SiteKnowledgeRepository,
                    expected_version: int, operation: str = 'search') -> None:
    repository.retire(domain, expected_version=expected_version, operation=operation)


def legacy_candidates() -> dict:
    """Unassigned candidates for operator migration; never a runtime fallback."""
    value = read_json(_STORE_PATH, default={})
    return deepcopy(value) if isinstance(value, dict) else {}


def adopt_legacy(domain: str, *, repository: SiteKnowledgeRepository,
                 scrape, verified_by: str, operation: str = 'search') -> dict:
    """Explicitly adopt one legacy candidate after a fresh, owned page proof."""
    from lib.site_doctor.verification import shape_errors
    revision = repository.read(domain, operation)
    try:
        extracted = _tail_call('site_knowledge.extract_legacy_candidate', {
            'legacy': legacy_candidates(),
            'domain': domain,
            'operation': operation,
            'verified_by': verified_by,
        })
    except _tail_bridge().RustRpcError as exc:
        if exc.error_type == 'ValidationError':
            from jsonschema import ValidationError
            raise ValidationError(exc.message) from None
        raise
    candidate = extracted['candidate']
    result = scrape(**candidate)
    error = shape_errors(result)
    if error:
        raise ValueError('Legacy candidate verification failed: ' + error)
    return pin_knowledge(
        domain, repository=repository, expected_version=revision.version,
        operation=operation, **candidate, verified_by=verified_by,
        evidence={'verified_count': len(result), 'migration': 'unassigned-legacy'},
        notes=extracted['notes'],
    )
