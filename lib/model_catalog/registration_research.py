"""Bounded official-source research for draft Model registrations (pure-Rust backed)."""
from __future__ import annotations

from copy import deepcopy
from datetime import date
import json
import threading
import time

from lib.error_envelope import _rust_bridge as _bridge
from lib.model_routing import ModelRoutingError
from lib.model_routing.display_names import resolve_display_name
from lib.model_routing.domain import public_projection
from lib.model_routing.registration import prepare_registration_document, registration_missing_fields

MAX_MODELS_PER_PASS = 2
MAX_MIGRATION_ROWS = 32
MAX_PAGES = 4
MAX_PAGE_CHARS = 4000
MAX_OUTPUT_TOKENS = 2048
_flight = threading.Lock()


def _official_domains(document, model):
    from lib.provider.provider_template_recipes import load_provider_templates
    return list(_bridge.call('mc_rr_official_domains', {
        'creators': document['creators'], 'templates': load_provider_templates(), 'creator_id': model['creator_id'],
    }, sanitize=True))


def _pending_supply_models(document, *, provider_id=None):
    from lib.provider.provider_template_recipes import load_provider_templates
    rows = _bridge.call('mc_rr_pending_supply_models', {
        'document': document, 'templates': load_provider_templates(), 'provider_id': provider_id,
    }, sanitize=True)
    for row in rows:
        row['display_name'] = resolve_display_name(row['model_id'])
    return list(rows)


def _search(query, *, seconds):
    from lib.search.search_runtime import ensure_search_runtime
    ensure_search_runtime()
    from tofu_search import search
    return search(query, max_results=MAX_PAGES, search_deadline_secs=seconds,
                  fetch_timeout=min(5, seconds), fetch_url_deadline_secs=min(8, seconds),
                  fetch_top_n=MAX_PAGES, fetch_max_chars_search=MAX_PAGE_CHARS,
                  filter_enabled=False, deepen_enabled=False)


def _capability_names():
    from lib.model_info.capability_taxonomy import KNOWN_CAPABILITIES
    return list(KNOWN_CAPABILITIES)


def _extract(model, evidence, *, owner_user_id, seconds, cancelled=None):
    from lib.llm_dispatch import dispatch_chat
    messages = _bridge.call('mc_rr_extract_messages', {
        'model': model, 'evidence': evidence, 'capability_taxonomy': _capability_names(),
    }, sanitize=True)
    content, _ = dispatch_chat(
        messages, owner_user_id=owner_user_id, max_tokens=MAX_OUTPUT_TOKENS, max_retries=1,
        max_429_attempts=1, timeout=seconds, log_prefix='ModelRegistrationResearch',
        exclude_models=[model['model_id']], abort_check=cancelled, defer_on_shared_contention=True,
    )
    if not isinstance(content, str) or len(content) > 16384:
        raise ValueError('research response exceeds budget')
    return json.loads(content)


def _candidate(model, proposal, evidence):
    from lib.model_info.catalog_supply import CHAT_FACES
    return dict(_bridge.call('mc_rr_validate_candidate', {
        'model': model, 'proposal': proposal, 'evidence': evidence,
        'missing_fields': registration_missing_fields(model), 'today': date.today().isoformat(),
        'known_capabilities': _capability_names(), 'chat_faces': sorted(CHAT_FACES),
    }, sanitize=True))


def _find_model(doc, key):
    return next((r for r in doc['models'] if (r['creator_id'], r['model_id']) == key), None)


def run_registration_research(repository, boundary, *, deadline, search=None, extract=None,
                              provider_id=None, cancelled=None):
    """Classify legacy rows, then research at most two pending Models via CAS."""
    if not _flight.acquire(blocking=False):
        return {'status': 'busy', 'researched': 0, 'ready': 0}
    try:
        cancelled = cancelled or (lambda: False)
        if cancelled() or deadline - time.monotonic() < 5:
            return {'status': 'skipped', 'researched': 0, 'ready': 0}
        authority = repository.get(boundary)
        working = deepcopy(authority.document)
        legacy_indices = _bridge.call('mc_rr_classify_legacy_models', {
            'models': working['models'], 'offerings': working['offerings'], 'provider_id': provider_id,
        }, sanitize=True)
        for idx in legacy_indices:
            working['models'][idx]['registration_state'] = 'pending_metadata'
        migrated = len(legacy_indices)
        if migrated:
            if cancelled() or time.monotonic() >= deadline:
                return {'status': 'skipped', 'researched': 0, 'ready': 0}
            authority = repository.compare_and_swap(boundary, working, expected_revision=authority.revision)
        drafts = [r for r in public_projection(authority.document)['models']
                  if r.get('registration_state') in {None, 'pending_metadata', 'pending_validation'}]
        pending_supply = _pending_supply_models(authority.document, provider_id=provider_id)
        unresolved_ids = [f"{r['creator_id']}::{r['model_id']}" for r in (*drafts, *pending_supply) if registration_missing_fields(r)]
        tick = int(time.time() // 3600) if provider_id is not None else date.today().toordinal()
        selected = _bridge.call('mc_rr_select_candidates', {
            'drafts': drafts, 'pending': pending_supply, 'offerings': authority.document['offerings'],
            'provider_accesses': authority.document['provider_accesses'], 'unresolved_ids': unresolved_ids,
            'provider_id': provider_id, 'tick': tick,
        }, sanitize=True)
        report = {'status': 'ok', 'classified': migrated, 'researched': 0, 'ready': 0, 'unresolved': 0}
        search, extract = search or _search, extract or _extract
        for model in selected:
            remaining = deadline - time.monotonic()
            if remaining < 5 or cancelled():
                break
            key = (model['creator_id'], model['model_id'])
            if not registration_missing_fields(model):
                current = repository.get(boundary)
                row = _find_model(current.document, key)
                if row is not None and row == _find_model(authority.document, key) and not cancelled():
                    previous = deepcopy(current.document)
                    row['registration_state'] = 'pending_metadata'
                    admitted = prepare_registration_document(current.document, previous=previous)
                    if time.monotonic() < deadline and not cancelled():
                        try:
                            authority = repository.compare_and_swap(boundary, admitted, expected_revision=current.revision)
                            report['ready'] += 1
                        except ModelRoutingError:
                            report['unresolved'] += 1
                else:
                    report['unresolved'] += 1
                continue
            domains = _official_domains(authority.document, model)
            if not domains:
                report['unresolved'] += 1
                continue
            report['researched'] += 1
            try:
                query = _bridge.call('mc_rr_build_query', {'model_id': model['model_id'], 'domains': domains})
                evidence = _bridge.call('mc_rr_filter_evidence', {
                    'rows': search(query, seconds=min(15, max(1, int(remaining)))), 'domains': domains,
                }, sanitize=True)
                remaining = deadline - time.monotonic()
                if not evidence or remaining < 5 or cancelled():
                    report['unresolved'] += 1
                    continue
                proposal = extract(model, evidence, owner_user_id=boundary.owner_user_id,
                                   seconds=min(20, int(remaining)), cancelled=cancelled)
                if cancelled() or time.monotonic() >= deadline:
                    report['unresolved'] += 1
                    break
                enriched = _candidate(model, proposal, evidence)
                current = repository.get(boundary)
                pending = next((r for r in _pending_supply_models(current.document, provider_id=provider_id)
                                if (r['creator_id'], r['model_id']) == key), None)
                merged = _bridge.call('mc_rr_prepare_enriched_document', {
                    'authority_doc': authority.document, 'current_doc': current.document,
                    'model': model, 'enriched': enriched, 'pending_row': pending, 'first_domain': domains[0],
                }, sanitize=True)
                if merged['stale']:
                    report['unresolved'] += 1
                    continue
                previous = deepcopy(current.document)
                updated_doc = merged['document']
                from lib.model_routing.catalog_identity import reconcile_catalog_identities
                reconcile_catalog_identities(updated_doc)
                admitted = prepare_registration_document(updated_doc, previous=previous)
                if _find_model(admitted, key)['registration_state'] != 'ready':
                    report['unresolved'] += 1
                    continue
                if cancelled() or time.monotonic() >= deadline:
                    report['unresolved'] += 1
                    break
                authority = repository.compare_and_swap(boundary, admitted, expected_revision=current.revision)
                report['ready'] += 1
            except (ValueError, ModelRoutingError, RuntimeError, OSError):
                report['unresolved'] += 1
        return report
    finally:
        _flight.release()
