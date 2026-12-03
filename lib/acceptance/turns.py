"""Owner acceptance of an ordinary assistant Turn and declared output versions (Rust-backed)."""

from lib.artifacts.core import get_artifact_meta, ArtifactNotFoundError
from lib.identity import PrincipalContext
from lib.server_boot._tail_bridge import call as _tail_call
from lib.storage import get_storage_client, StorageError
from lib.turn_lifecycle import get_turn, get_attempt, LifecycleNotFound
from .contract import validate
from .dependencies import current_facts, project_dependencies
from .review import (
    ReviewRecords, ReviewConflict, _call_review, project_criteria, save_decision,
)


def _owned_turn(conversation_id, turn_id, principal):
    try:
        turn = get_turn(conversation_id, turn_id, user_id=principal.require_owner(context='Turn review'))
    except StorageError as exc:
        if exc.code in {'database_forbidden', 'database_not_found'}:
            raise LifecycleNotFound('Turn unavailable') from exc
        raise
    if turn['actor'] != 'assistant' or turn['laneId'] != 'main':
        raise LifecycleNotFound('Ordinary assistant Turn unavailable')
    return turn


class TurnReview(ReviewRecords):
    def __init__(self, conversation_id, turn_id, principal, *, turn=None, attempt=None, client=None):
        self.conversation_id = conversation_id
        self.turn_id = turn_id
        from .continuity import review_source
        turn = turn if turn is not None else _owned_turn(conversation_id, turn_id, principal)
        source = review_source(turn, principal, attempt=attempt)
        self.source = source
        self.turn = turn
        record_turn_id = source['turn'] if source is not None else turn_id
        self.bound_attempt = turn.get('currentAttemptId')
        super().__init__(principal, 'turn_review_v1', {
            'requirements': [conversation_id, record_turn_id], 'decisions': [conversation_id, record_turn_id],
        }, client or get_storage_client)

    def artifact(self, artifact_id):
        try:
            meta = get_artifact_meta(artifact_id, user_id=self.owner)
        except StorageError as exc:
            if exc.code == 'database_forbidden':
                raise ArtifactNotFoundError('Unavailable') from exc
            raise
        if meta['conv_id'] != self.conversation_id:
            raise ArtifactNotFoundError('Unavailable')
        return meta

    def outputs(self, requirements):
        metas = {}
        for slot in requirements.get('outputs', []):
            aid = slot['artifactId']
            try:
                meta = self.artifact(aid)
                metas[aid] = {'id': meta['id'], 'content_sha256': meta['content_sha256']}
            except ArtifactNotFoundError:
                pass
        turn_slice = {k: self.turn[k] for k in ('currentAttemptId', 'modelContextRevision', 'projectionRevision') if k in self.turn}
        return _tail_call('acceptance.turn_build_outputs', {
            'turn_id': self.turn_id, 'turn': turn_slice,
            'requirements': requirements, 'artifact_metas': metas,
        })

    def view(self, *, refresh=True):
        if refresh:
            self.turn = _owned_turn(self.conversation_id, self.turn_id, self.principal)
        if self.turn.get('currentAttemptId') != self.bound_attempt:
            raise ReviewConflict('Turn execution changed; reload before review')
        if refresh and self.source is not None:
            from .continuity import review_source
            if review_source(self.turn, self.principal) != self.source:
                raise ReviewConflict('Turn review source changed; reload before review')
        requirements, revision = self.read('requirements')
        decisions, decisions_revision = self.read('decisions')
        outputs = self.outputs(requirements)
        items_map = decisions.get('items', {})
        criteria_ids = [item['id'] for item in requirements.get('criteria', [])]
        bindings = [b for cid in criteria_ids for b in items_map.get(cid, {}).get('factBindings', [])]
        facts = current_facts(self.conversation_id, self.principal, bindings)
        deps_by_id = {
            cid: project_dependencies((items_map.get(cid) or {}).get('factBindings', []), facts)
            for cid in criteria_ids
        }
        view = _tail_call('acceptance.turn_project_view', {
            'conversation_id': self.conversation_id, 'turn_id': self.turn_id,
            'turn_status': self.turn['status'], 'requirements': requirements,
            'requirements_revision': revision, 'decisions': decisions,
            'decisions_revision': decisions_revision, 'outputs': outputs,
            'dependencies_by_id': deps_by_id,
        })
        return validate(view, 'TurnReviewView')


def read_review(conversation_id: str, turn_id: str, *, principal: PrincipalContext) -> dict:
    return TurnReview(conversation_id, turn_id, principal).view(refresh=False)


def read_requirements(conversation_id: str, turn_id: str, *, principal: PrincipalContext) -> dict:
    """Requirement-only port: no decisions, fact graph or artifact body reads."""
    return _requirements(conversation_id, turn_id, principal, turn=_owned_turn(conversation_id, turn_id, principal))


def _requirements(conversation_id, turn_id, principal, *, turn=None, attempt=None, client=None):
    review = TurnReview(conversation_id, turn_id, principal, turn=turn, attempt=attempt, client=client)
    requirements, revision = review.read('requirements')
    return {
        **project_criteria(requirements, revision),
        'outputs': [{k: slot[k] for k in ('id', 'label', 'artifactId')} for slot in requirements.get('outputs', [])],
    }


def execution_requirements_read_requests(conversation_id: str, turn_id: str, attempt_id: str, *,
                                         principal: PrincipalContext) -> list:
    from lib.turn_lifecycle import attempt_read_request, turn_read_request
    owner = principal.require_owner(context='Turn execution requirements')
    record = ReviewRecords(principal, 'turn_review_v1', {'requirements': [conversation_id, turn_id]},
                           get_storage_client)
    return [
        attempt_read_request(attempt_id, user_id=owner, include_execution_config=True),
        turn_read_request(conversation_id, turn_id, user_id=owner, include_projection=False),
        ('record.get', record.payload('requirements')),
    ]


def read_execution_requirements(conversation_id: str, turn_id: str, attempt_id: str,
                                task_id: str, *, principal: PrincipalContext, reads=None) -> dict | None:
    owner = principal.require_owner(context='Turn execution requirements')
    attempt = get_attempt(attempt_id, user_id=owner, include_execution_config=True, reads=reads)
    if (attempt['conversationId'], attempt['turnId'], attempt['taskId']) != (conversation_id, turn_id, task_id):
        raise LifecycleNotFound('Turn execution binding unavailable')
    turn = get_turn(conversation_id, turn_id, user_id=owner, include_projection=False, reads=reads)
    if turn['currentAttemptId'] != attempt_id:
        raise LifecycleNotFound('Turn execution was superseded')
    if turn['actor'] != 'assistant' or turn['laneId'] != 'main':
        return None
    return _requirements(conversation_id, turn_id, principal, turn=turn, attempt=attempt, client=reads)


def update_review(conversation_id: str, turn_id: str, command: dict, *, principal: PrincipalContext) -> dict:
    validate(command, 'TurnReviewCommand')
    if principal.kind != 'user':
        raise PermissionError('Turn owner review requires a user principal')
    review = TurnReview(conversation_id, turn_id, principal)
    if command['action'] == 'requirements':
        _owned_turn(conversation_id, turn_id, principal)
        previous, revision = review.read('requirements')
        checked = _call_review('acceptance.turn_prepare_requirements_update', {
            'command': command, 'previous': previous, 'revision': revision, 'only_validate_slots': True,
        })
        for aid in checked['artifact_ids']:
            review.artifact(aid)
        prepared = _call_review('acceptance.turn_prepare_requirements_update', {
            'command': command, 'previous': previous, 'revision': revision,
        })
        review.put('requirements', prepared['record'], revision)
    else:
        current = review.view()
        prepared = _call_review('acceptance.turn_prepare_decision', {'command': command, 'current': current})
        save_decision(review, command, prepared['criterion'], {'outputBindings': prepared['captured']}, conversation_id)
    return review.view()
