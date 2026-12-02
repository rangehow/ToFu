"""Final search evidence diagnostics shared by delivery adapters.

Entry: attach_search_diagnostics. Consumes received engine and candidate facts
without starting work, changing evidence, or treating missing matches as proof
of absence. Public SearchResultList identity remains with the orchestrator.
"""
import requests

from tofu_search._rust_bridge import bridge as _rb
from tofu_search.log import get_logger

logger = get_logger(__name__)


def engine_error_fact(name, error):
    """Project safe typed facts; keep raw exception text out of model formatting."""
    if isinstance(error, (requests.Timeout, TimeoutError)):
        return {'kind': 'timeout'}
    if isinstance(error, requests.HTTPError):
        status = getattr(getattr(error, 'response', None), 'status_code', None)
        if type(status) is not int:
            # The common engine envelope raises this exact local message when
            # no Response object is attached. Do not parse arbitrary errors.
            prefix = f'{name} returned HTTP '
            detail = str(error)
            suffix = detail[len(prefix):] if detail.startswith(prefix) else ''
            status = int(suffix) if suffix.isascii() and suffix.isdigit() else None
        if type(status) is int and 100 <= status <= 599:
            return {'kind': 'http_status', 'status': status}
    return {'kind': 'error'}


def attach_search_diagnostics(final_results, *, query, engines_run, engine_counts,
                               engine_errors, engine_error_facts, engine_empty, engine_unavailable,
                               engine_warnings, engine_unrelated, deadline_hit,
                               deadline_secs,
                               constraint_scopes, constraint_rejected, unverified,
                               unverified_preview, irrelevant_urls, fallback_attempts):
    existing_diag = dict(getattr(final_results, '_search_diag', None) or {})
    unverified_candidates = [
        {'url': r['url'], 'title': str(r.get('title') or '')[:160],
         **{key: r[key] for key in ('similar_snippets', 'similar_snippets_omitted') if key in r}}
        for r in unverified_preview
    ]
    diag = _rb.call('engine_ops', {
        'action': 'build_search_diagnostics',
        'usable_count': len(final_results),
        'engines_run_count': len(engines_run),
        'engine_ok': list(engine_counts),
        'engine_empty': list(engine_empty),
        'engine_errors': dict(engine_errors),
        'engine_error_facts': dict(engine_error_facts),
        'engine_unavailable': dict(engine_unavailable),
        'engine_warnings': dict(engine_warnings) if isinstance(engine_warnings, dict) else engine_warnings,
        'engine_unrelated': dict(engine_unrelated),
        'deadline_hit': bool(deadline_hit),
        'deadline_secs': int(deadline_secs),
        'site_constraints': [scope for _, scope in constraint_scopes],
        'constraint_rejected': int(constraint_rejected),
        'fallback_attempts': list(fallback_attempts),
        'weak_match_count': sum(r.get('relevance') == 'weak_match' for r in unverified),
        'unverified_count': len(unverified),
        'unverified_candidates': unverified_candidates,
        'irrelevant_count': len(irrelevant_urls),
        'existing_diag': existing_diag,
    }, sanitize=True, strict=False)
    if not final_results:
        logger.warning('[Search] 0 final results — diag: reason=%s errors=%s empty=%s query=%r',
                       diag.get('reason'), list(engine_errors.keys()), engine_empty, query[:80])
    final_results._search_diag = diag
