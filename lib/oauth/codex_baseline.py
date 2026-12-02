"""Build an owner-consented Codex baseline in a caller-owned CAS candidate."""
from lib.model_routing.domain import ModelRoutingError
from lib.oauth._rust_bridge import call as _rust_call


def _at_revision(repository, boundary, expected_revision):
    current = repository.get(boundary)
    if type(expected_revision) is not int or expected_revision != current.revision:
        raise ModelRoutingError('model-routing revision has changed', kind='model_routing_revision_conflict')
    return current


def establish_owner_codex_baseline(repository, boundary, *, expected_revision: int):
    from copy import deepcopy
    from lib.llm.llm_errors import SubscriptionCredentialUnavailableError, SubscriptionLoginRequiredError
    from lib.oauth.codex_catalog import fetch_codex_registration_evidence

    _at_revision(repository, boundary, expected_revision)
    try:
        evidence = fetch_codex_registration_evidence(boundary, expected_revision=expected_revision)
    except (RuntimeError, ValueError, OSError, SubscriptionCredentialUnavailableError,
            SubscriptionLoginRequiredError) as exc:
        raise ModelRoutingError('Authenticated Codex catalog is unavailable', kind='codex_baseline_unavailable') from exc
    if evidence is None or evidence.boundary != boundary or evidence.observed_revision != expected_revision:
        raise ModelRoutingError('Authenticated Codex catalog is unavailable', kind='codex_baseline_unavailable')
    current = _at_revision(repository, boundary, expected_revision)
    candidate = deepcopy(current.document)
    baseline_codex_history(candidate, account_fingerprint=evidence.account_fingerprint,
                           catalog_rows=[{'slug': w} for w in sorted(evidence.wires)], preserve_complete=True)
    return current if candidate == current.document else repository.compare_and_swap(
        boundary, candidate, expected_revision=expected_revision)


def disable_owner_codex_registration(repository, boundary, *, expected_revision: int):
    current = _at_revision(repository, boundary, expected_revision)
    res = _rust_call('disable_codex_seen_history', {'document': current.document})
    return repository.compare_and_swap(boundary, res['document'], expected_revision=expected_revision) if res['changed'] else current


def baseline_codex_history(document, *, account_fingerprint, catalog_rows, preserve_complete=False):
    if not isinstance(account_fingerprint, str):
        raise ModelRoutingError('Codex account identity is unavailable', kind='codex_baseline_unavailable')
    if not isinstance(catalog_rows, (list, tuple)):
        raise ModelRoutingError('Codex catalog is unavailable', kind='codex_baseline_unavailable')
    updated = _rust_call('baseline_codex_history', {
        'document': document, 'account_fingerprint': account_fingerprint,
        'catalog_rows': list(catalog_rows), 'preserve_complete': bool(preserve_complete),
    }, sanitize=True)
    document.clear()
    document.update(updated)
    return document
