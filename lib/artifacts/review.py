"""Owner review of immutable artifact versions, independent of task completion."""

from lib.acceptance.review import (
    ReviewConflict, ReviewRecords, generate_requirements, project_decisions, review_status, save_decision,
)
from lib.error_envelope._rust_bridge import call as _call, register_error_type
from lib.identity import PrincipalContext
from lib.storage import StorageError, get_storage_client
from .core import ArtifactNotFoundError, get_artifact_meta
from .review_contract import validate

NAMESPACE = 'artifact_review_v1'
register_error_type('ReviewConflict', lambda _r, msg: ReviewConflict(msg))


def _owned_meta(artifact_id, owner):
    try:
        return get_artifact_meta(artifact_id, user_id=owner)
    except StorageError as exc:
        if exc.code == 'database_forbidden':
            raise ArtifactNotFoundError('Unavailable') from exc
        raise


class _Review(ReviewRecords):
    def __init__(self, artifact_id: str, principal: PrincipalContext):
        self.principal = principal
        self.owner = principal.require_owner(context='artifact review')
        self.meta = _owned_meta(artifact_id, self.owner)
        current, seen = self.meta, {artifact_id}
        while current.get('parent_id'):
            parent_id = current['parent_id']
            _call('art_review_check_lineage_step', {'parent_id': parent_id, 'seen': list(seen)})
            seen.add(parent_id)
            current = _owned_meta(parent_id, self.owner)
            _call('art_review_check_lineage_step', {'parent_conv_id': current['conv_id'], 'root_conv_id': self.meta['conv_id']})
        self.root_id = current['id']
        super().__init__(principal, NAMESPACE, {'requirements': self.root_id, 'decisions': artifact_id},
                         get_storage_client, operation_prefix='artifact-review')

    def view(self):
        requirements = self.criteria()
        decisions, decisions_revision = self.read('decisions')
        projected = project_decisions(
            requirements['criteria'], decisions, self.meta['conv_id'], self.principal,
            lambda _i, ev: ev['artifactDigest'] == self.meta['content_sha256'] and ev['artifactId'] == self.meta['id'])
        return validate(_call('art_review_build_view', {
            'meta': self.meta, 'lineage_id': self.root_id, 'requirements': requirements,
            'decisions_revision': decisions_revision, 'projected': projected, 'status': review_status(projected),
        }, sanitize=True), 'ArtifactReviewView')


def read_review(artifact_id: str, *, principal: PrincipalContext) -> dict:
    return _Review(artifact_id, principal).view()


def read_criteria(artifact_id: str, *, principal: PrincipalContext) -> dict:
    return _Review(artifact_id, principal).criteria()


def update_review(artifact_id: str, command: dict, *, principal: PrincipalContext) -> dict:
    validate(command)
    review = _Review(artifact_id, principal)
    current = review.view()
    previous, revision = review.read('requirements') if command.get('action') == 'requirements' else (None, None)
    checked = _call('art_review_check_command', {
        'principal_kind': principal.kind, 'command': command, 'current': current,
        'artifact_id': artifact_id, 'req_revision': revision,
    })
    if checked['action'] == 'requirements':
        review.put('requirements', generate_requirements(command, previous), revision)
    else:
        save_decision(review, command, checked['item'], checked['evidence'], review.meta['conv_id'])
    return review.view()
