"""Working-fact evidence adapter for the shared owner review authority (Rust-backed)."""

from lib.error_envelope import BadRequest
from lib.memory.working_facts.dependencies import assess_dependency
from lib.server_boot._tail_bridge import call as _tail_call


def current_facts(conversation_id, principal, bindings):
    if not bindings:
        return {}
    from lib.memory.working_facts.service import query_dependency_facts
    view = query_dependency_facts(conversation_id, principal=principal,
                                  ids=[item['id'] for item in bindings])
    return {item['id']: item for item in view['facts']}


def project_dependencies(bindings, facts):
    projected = []
    for binding in bindings:
        fact = facts.get(binding['id'])
        status, reasons = assess_dependency(fact, binding['revision'], binding['revision'])
        projected.append({
            'id': binding['id'], 'boundRevision': binding['revision'],
            'currentRevision': fact['revision'] if fact else None,
            'status': status, 'reasons': reasons,
        })
    return projected


def capture_bindings(conversation_id, principal, bindings):
    from .review import ReviewConflict
    try:
        _tail_call('acceptance.validate_fact_bindings', {'bindings': bindings, 'check_only_unique': True})
        facts = current_facts(conversation_id, principal, bindings)
        projected = project_dependencies(bindings, facts)
        return _tail_call('acceptance.validate_fact_bindings', {
            'bindings': bindings, 'projected_deps': projected, 'facts': facts,
        })
    except RuntimeError as exc:
        et = getattr(exc, 'error_type', '')
        if et == 'BadRequest':
            raise BadRequest(exc.message, field=exc.extra.get('field', '')) from None
        if et == 'ReviewConflict':
            raise ReviewConflict(exc.message) from None
        raise
