"""Stateless authenticated automation management application boundary (Rust-backed views)."""

from copy import deepcopy
import time

from lib.billing import _rust_bridge
from .definitions import prepare_definition
from .errors import AutomationConflict, AutomationError
from .execution_repository import AutomationExecutionRepository
from .management_contract import limits, validate
from .registry import builtin_registry
from .repository import VersionedEntity
from .transitions import occurrence_id


def definition_view(entity):
    return _rust_bridge.call('auto_definition_view', {'id': entity.id, 'version': entity.version, 'value': entity.value}, strict=True)


def run_view(entity):
    return _rust_bridge.call('auto_run_view', {'id': entity.id, 'version': entity.version, 'value': entity.value}, strict=True)


_DEFAULT_PROJECT_RESOLVER = object()


class AutomationManagement:
    def __init__(self, principal, *, client_factory=None, clock=time.time, project_resolver=_DEFAULT_PROJECT_RESOLVER):
        self.repository = AutomationExecutionRepository(principal, **({'client_factory': client_factory} if client_factory is not None else {}))
        self.principal, self.clock = principal, clock
        from .projects import AutomationProjects
        self.projects_repository = AutomationProjects(principal, client_factory=client_factory, clock=clock)
        self.project_resolver = self.projects_repository.owns if project_resolver is _DEFAULT_PROJECT_RESOLVER else project_resolver

    def _require(self, *scopes):
        self.principal.require_scope('automations:read')
        for scope in scopes:
            self.principal.require_scope(scope)

    def _owned(self, kind, entity_id):
        if (entity := self.repository.get(kind, entity_id)) is None:
            raise AutomationError('automation_not_found', 'Automation resource does not exist')
        return entity

    def _project(self, definition):
        if not (project := definition.get('projectId')):
            return
        if self.project_resolver is None:
            raise AutomationError('automation_project_unavailable', 'Owned project resolution is unavailable')
        if not self.project_resolver(self.principal, project):
            raise AutomationError('automation_not_found', 'Automation project does not exist')

    @staticmethod
    def _limit(value):
        if type(value) is not int or not 1 <= value <= limits()['pageRows']:
            raise AutomationError('invalid_page_limit', 'Automation page limit must be 1..8')
        return value

    def presentations(self, conversation_id, attempt_id, *, limit=8, after=''):
        self._require()
        from .presentation_query import presentations
        return presentations(self.repository, conversation_id, attempt_id, limit=self._limit(limit), after=after)

    def projects(self, *, limit=8, after=''):
        self._require()
        from .projects import project_view, validate_binding
        rows, cursor = self.projects_repository.repository.page('target', limit=self._limit(limit), after=after)
        return {'items': [project_view(validate_binding(r)) for r in rows], 'nextCursor': cursor}

    def project(self, entity_id):
        self._require()
        from .projects import project_view
        if (row := self.projects_repository.binding(entity_id)) is None:
            raise AutomationError('automation_not_found', 'Automation project does not exist')
        return project_view(row)

    def update_project(self, body):
        self._require('automations:manage')
        return self.projects_repository.update(body)

    def skill_source(self):
        self._require()
        from lib.skills.automation.source_settings import AutomationSkillSources
        return AutomationSkillSources(self.principal, client_factory=self.repository._factory, clock=self.clock).settings()

    def update_skill_source(self, body):
        self._require('automations:manage', 'skills:install')
        from lib.skills.automation.source_settings import AutomationSkillSources
        return AutomationSkillSources(self.principal, client_factory=self.repository._factory, clock=self.clock).update(body)

    def actions(self):
        self._require()
        return {'items': builtin_registry().documents()}

    def definitions(self, *, limit=8, after=''):
        self._require()
        rows, cursor = self.repository.page('definition', limit=self._limit(limit), after=after)
        return {'items': [definition_view(r) for r in rows], 'nextCursor': cursor}

    def definition(self, entity_id):
        self._require()
        return definition_view(self._owned('definition', entity_id))

    def publish(self, entity_id, body):
        self._require('automations:manage')
        validate('PublishRequest', body)
        if body['definition']['id'] != entity_id:
            raise AutomationError('automation_identity_mismatch', 'Definition ID must match the requested resource')
        prepared = prepare_definition(body['definition'])
        self._project(prepared.definition)
        return definition_view(self.repository.publish(prepared, expected_version=body['expectedRevision'], request_id=body['requestId'], now=self.clock()))

    def inactive(self, entity_id, body, *, retire=False):
        self._require('automations:manage')
        validate('RevisionRequest', body)
        entity, expected = self._owned('definition', entity_id), body['expectedRevision']
        if entity.version != expected:
            if entity.version != expected + 1 or entity.value.get('publicationCommand', {}).get('id') != body['requestId']:
                raise AutomationConflict('Automation definition revision changed')
            entity = VersionedEntity(entity.id, expected, entity.document_json)
        op = self.repository.retire_definition if retire else self.repository.pause_definition
        return definition_view(op(entity, now=self.clock(), request_id=body['requestId']))

    def _manual_trigger(self, entity_id, body, now):
        event = {'id': 'manual:' + body['requestId'], 'kind': 'manual', 'occurredAt': now, 'origin': 'human', 'evidence': {}, 'automationChain': []}
        if (existing := self.repository.get('run', occurrence_id(entity_id, event))) is not None:
            frozen = existing.value['trigger']
            if existing.value['definitionRevision'] != body['expectedRevision'] or any(frozen.get(k) != event[k] for k in ('id', 'kind', 'origin', 'evidence', 'automationChain')):
                raise AutomationConflict('Manual occurrence request changed')
            return deepcopy(frozen)
        definition = self._owned('definition', entity_id)
        if definition.version != body['expectedRevision']:
            raise AutomationConflict('Automation definition revision changed')
        self._project(definition.value['definition'])
        if pid := definition.value['definition'].get('projectId'):
            event['projectId'] = pid
        return event

    def start(self, entity_id, body):
        self._require('automations:execute')
        validate('StartRequest', body)
        now = self.clock()
        event = self._manual_trigger(entity_id, body, now)
        try:
            run = self.repository.admit(entity_id, event, now=now, expected_definition_version=body['expectedRevision'])
        except AutomationConflict:
            if self.repository.get('run', occurrence_id(entity_id, event)) is None:
                raise
            run = self.repository.admit(entity_id, self._manual_trigger(entity_id, body, now), now=now, expected_definition_version=body['expectedRevision'])
        return run_view(run)

    def history(self, entity_id, *, limit=8, before=''):
        self._require()
        self._owned('definition', entity_id)
        rows, cursor = self.repository.run_history(entity_id, limit=self._limit(limit), before=before)
        return {'items': [run_view(r) for r in rows], 'nextCursor': cursor}

    def run(self, entity_id):
        self._require()
        return run_view(self._owned('run', entity_id))

    def cancel(self, entity_id, body):
        self._require('automations:manage')
        validate('CancelRequest', body)
        return run_view(self.repository.cancel(entity_id, request_id=body['requestId'], reason=body['reason'], now=self.clock()))

    def approve(self, entity_id, body):
        self._require('automations:manage', 'automations:execute')
        validate('ApproveRequest', body)
        return run_view(self.repository.approve(entity_id, step_id=body['stepId'], expected_version=body['expectedRevision'], request_id=body['requestId'], now=self.clock()))
