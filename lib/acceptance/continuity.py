"""Bind owner requirements to an accepted continuation's original review scope (Rust-backed)."""

from lib.conversation_sync.execution_identity import REVIEW_SOURCE_CONFIG_KEY, REVIEW_SOURCE_SCHEMA
from lib.server_boot._tail_bridge import call as _tail_call
from lib.turn_lifecycle import get_attempt, get_turn, LifecycleNotFound


def _check(payload):
    try:
        return _tail_call('acceptance.validate_review_source', payload, sanitize=True, strict=False)
    except RuntimeError as exc:
        if getattr(exc, 'error_type', '') == 'LifecycleNotFound':
            raise LifecycleNotFound(exc.message) from None
        raise


def _owned_attempt(turn, principal, *, require_tenant=True):
    owner = principal.require_owner(context='Turn review continuity')
    attempt = get_attempt(turn['currentAttemptId'], user_id=owner, include_execution_config=True)
    _check({
        'step': 'owned_attempt', 'turn': turn, 'attempt': attempt,
        'tenant': str(principal.tenant_id or ''), 'require_tenant': require_tenant,
    })
    return attempt


def review_source(turn, principal, *, attempt=None):
    """Return a validated flat source, or None for a Turn's own review records."""
    if not turn.get('currentAttemptId'):
        return None
    attempt = attempt if attempt is not None else _owned_attempt(turn, principal, require_tenant=False)
    tenant = str(principal.tenant_id or '')
    source = _check({
        'step': 'source_step1', 'turn': turn, 'attempt': attempt,
        'owner': principal.require_owner(), 'tenant': tenant,
        'config_key': REVIEW_SOURCE_CONFIG_KEY, 'schema': REVIEW_SOURCE_SCHEMA,
    })
    if source is None:
        return None
    original = get_turn(source['conversation'], source['turn'], user_id=source['owner'], include_projection=False)
    _check({'step': 'source_step2', 'source': source, 'original_turn': original})
    origin_attempt = _owned_attempt(original, principal)
    return _check({
        'step': 'source_step3', 'source': source, 'origin_attempt': origin_attempt,
        'config_key': REVIEW_SOURCE_CONFIG_KEY,
    })


def capture_review_source(conversation_id, turn_id, attempt_id, task_id, *, principal):
    """Trusted command port; its caller proves the accepted continuation relation."""
    owner = principal.require_owner(context='Turn review source capture')
    turn = get_turn(conversation_id, turn_id, user_id=owner)
    _check({'step': 'capture_turn', 'turn': turn, 'attempt_id': attempt_id})
    attempt = _owned_attempt(turn, principal)
    built = _check({
        'step': 'capture_task', 'attempt': attempt, 'owner': owner,
        'tenant': str(principal.tenant_id or ''), 'conversation_id': conversation_id,
        'turn_id': turn_id, 'attempt_id': attempt_id, 'task_id': task_id or '',
    })
    source = review_source(turn, principal, attempt=attempt)
    return source if source is not None else built
