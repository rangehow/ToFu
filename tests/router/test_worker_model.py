"""Worker grants use the owner's current Coordinator selection unless overridden (R5)."""
from __future__ import annotations

from types import SimpleNamespace

import pytest

from lib.project_dispatch import delegation
from lib.project_dispatch.delegation import (
    capture_worker_policy, issued_worker_policy, policy_for_task, resolve_worker_model,
)
from lib.project_dispatch.repository import CONTRACT

pytestmark = pytest.mark.unit
OWNER = 7
CATALOG = [{'function': {'name': name}} for name in
           ('run_command', 'read_files', *CONTRACT['continuationTools'])]


class Dispatch:
    owner = OWNER

    def __init__(self):
        self.settings = {}
        self.reads = 0

    def _conversation(self, conversation_id):
        assert conversation_id == 'coordinator'
        self.reads += 1
        return self.settings


@pytest.fixture
def task(monkeypatch):
    import lib
    dispatch = Dispatch()
    monkeypatch.setattr(lib, 'LLM_MODEL', 'owner-default-model')
    value = {'id': 'coordinator-task', 'convId': 'coordinator', '_userId': OWNER,
             'config': {'codeExecEnabled': True},
             '_coordinatorDispatchScope': {'project_path': '/work/project', 'binding_revision': 1,
                                           'conversation_id': 'coordinator', 'user_id': OWNER}}
    return SimpleNamespace(value=value, dispatch=dispatch)


def _issue(task):
    capture_worker_policy(task.value, task.value['config'], CATALOG, 'router-light-model')
    return task.value['_coordinatorWorkerPolicy']


def test_tool_assembly_never_reads_the_setting_and_workers_skip_the_coordinator_model(task):
    task.dispatch.settings.update(model='router-current-model', workerModel='worker-strong-model')
    policy = _issue(task)
    assert policy.model is None and policy.coordinator_model == 'router-light-model'
    assert task.dispatch.reads == 0
    issued = issued_worker_policy(task.dispatch, task.value)
    assert issued.model == 'worker-strong-model'
    continuation = policy_for_task(task.dispatch, task.value, None)['continuation']
    assert continuation['model'] == 'router-light-model'
    assert continuation['workerModel'] == 'router-light-model'  # frozen source controls, not live dispatch


def test_absent_session_selection_uses_the_owner_default_not_the_frozen_attempt(task):
    _issue(task)
    assert issued_worker_policy(task.dispatch, task.value).model == 'owner-default-model'
    task.dispatch.settings['model'] = 'current-session-model'
    assert issued_worker_policy(task.dispatch, task.value).model == 'current-session-model'


def test_no_model_at_all_is_an_explicit_refusal(task, monkeypatch):
    import lib
    monkeypatch.setattr(lib, 'LLM_MODEL', '')
    _issue(task)
    with pytest.raises(PermissionError, match='No Worker model'):
        resolve_worker_model(task.dispatch, task.value)



def test_router_without_a_model_choice_runs_forwarded_requests_on_the_owner_default(task, monkeypatch):
    """A Project Router made by create/provision stores no model until the owner sends
    from its composer. A request the Global Router forwarded there ran with model '':
    any free slot answered, tool assembly issued no Coordinator model and every
    delegation was refused. It runs on the owner's default model, like its Workers."""
    from lib.scheduler import conversation_dispatch
    from lib.tasks_pkg.model_config import _resolve_model_config
    created = []
    settings = {'projectPath': '/work/project', 'folderId': 'folder'}
    monkeypatch.setattr(conversation_dispatch, 'get_storage_client', lambda: SimpleNamespace(
        query=lambda operation, payload: {'metadata': {'settings': dict(settings)}}))

    def create_turn(conversation, owner, payload, **kwargs):
        created.append(payload)
        return SimpleNamespace(value={'attempt': {'taskId': 'coordinator-task'}})
    monkeypatch.setattr(conversation_dispatch, 'conversation_turn_commands',
                        SimpleNamespace(create_turn=create_turn))
    outcome = conversation_dispatch.dispatch_scheduled_turn(
        'coordinator', {'role': 'user', 'content': 'Forwarded owner request'}, {}, user_id=OWNER,
        command_id='router-forward:spec', log_prefix='[Router]', input_actor='human',
        inject_mode='steer')
    assert outcome.disposition == 'started'
    config = created[0]['config']
    assert config['model'] == config['preset'] == 'owner-default-model'
    capture_worker_policy(task.value, config, CATALOG,
                          _resolve_model_config(config, 'coordinator-task')['model'])
    continuation = policy_for_task(task.dispatch, task.value, None)['continuation']
    assert continuation['model'] == continuation['workerModel'] == 'owner-default-model'

@pytest.mark.parametrize('controls', [
    {'model': 'coordinator-model'},
    {'model': 'coordinator-model', 'workerModel': 'worker-model'},
])
def test_continuations_resolve_the_current_worker_model_not_the_frozen_one(task, monkeypatch, controls):
    """A continuation must not replay the model its grant froze: after a provider
    refusal the owner changes workerModel once and the same request's Workers
    follow it (lib/conversations/session_model.py). Its own model stays frozen."""
    from lib.project_dispatch import continuation
    task.dispatch.settings['workerModel'] = 'worker-current-model'
    row = {'request': {'delegation': {'policy': {'config': {}, 'continuation': {
        'version': 1, 'workerTools': ['run_command'], 'tools': ['report_to_user'], **controls}}}}}
    monkeypatch.setattr(continuation, 'current_continuation', lambda task, **kwargs: row)
    capture_worker_policy(task.value, {}, CATALOG, 'ignored-assembly-model')
    assert task.dispatch.reads == 0
    policy = issued_worker_policy(task.dispatch, task.value)
    assert policy.model == 'worker-current-model' and policy.coordinator_model == 'coordinator-model'


def test_a_continuation_without_a_resolvable_setting_keeps_its_issued_model(task, monkeypatch):
    from lib.project_dispatch import continuation
    import lib
    monkeypatch.setattr(lib, 'LLM_MODEL', '')
    row = {'request': {'delegation': {'policy': {'config': {}, 'continuation': {
        'version': 1, 'model': 'coordinator-model', 'workerModel': 'worker-issued-model',
        'workerTools': ['run_command'], 'tools': ['report_to_user']}}}}}
    monkeypatch.setattr(continuation, 'current_continuation', lambda task, **kwargs: row)
    capture_worker_policy(task.value, {}, CATALOG, 'ignored-assembly-model')
    assert task.value['_coordinatorWorkerPolicy'].model == 'worker-issued-model'


def test_owner_choice_passes_route_admission_before_it_is_stored(monkeypatch):
    import lib.model_routing as routing
    resolved = []

    class Repository:
        def get(self, boundary):
            resolved.append(boundary)
            return SimpleNamespace(document={'owner': boundary.owner_user_id})

    def resolve(document, model):
        if model != 'known-model':
            raise routing.ModelRoutingError('unknown model', field='model')
        return 'selection'
    monkeypatch.setattr(routing, 'ModelRoutingRepository', Repository)
    monkeypatch.setattr(routing, 'resolve_compatible_model', resolve)
    assert delegation.admit_worker_model(OWNER, ' known-model ', tenant_id='tenant') == 'known-model'
    assert resolved[0].owner_user_id == OWNER and resolved[0].tenant_id == 'tenant'
    with pytest.raises(ValueError, match='not routable'):
        delegation.admit_worker_model(OWNER, 'made-up-model')
    with pytest.raises(ValueError):
        delegation.admit_worker_model(OWNER, '   ')


def test_set_worker_model_writes_and_clears_the_coordinator_setting(monkeypatch):
    from lib.conversations.project_coordination import ProjectCoordinationRepository
    from lib.conversations import settings_store
    settings = {'projectPath': '/work/project'}

    class Store:
        def __call__(self, **kwargs):
            return self

        def query(self, operation, payload):
            return {'value': {'user_id': OWNER, 'projectPath': '/work/project',
                              'conversationId': 'coordinator'}, 'version': 1}

    class Conversations:
        def get(self, conversation_id, *, user_id, include_messages):
            return SimpleNamespace(metadata={'settings': dict(settings)})

    def update(conversation_id, mutate, *, user_id):
        assert (conversation_id, user_id) == ('coordinator', OWNER)
        mutate(settings)
        return settings
    monkeypatch.setattr(settings_store, 'update_conversation_settings', update)
    monkeypatch.setattr(delegation, 'admit_worker_model', lambda owner, model, tenant_id=None: model.strip())
    repository = ProjectCoordinationRepository(OWNER, client=Store(), conversations=Conversations())
    assert repository.set_worker_model('/work/project', 'strong-model')['workerModel'] == 'strong-model'
    assert settings['workerModel'] == 'strong-model'
    assert repository.worker_model('/work/project') == 'strong-model'
    assert repository.set_worker_model('/work/project', None)['workerModel'] == ''
    assert 'workerModel' not in settings


def test_settings_vocabulary_declares_the_server_owned_worker_model():
    from lib.conversation_sync.settings_policy import CONVERSATION_SETTINGS_CONTRACT
    for key in ('workerModel', 'fastWorkerModel', 'reviewerModel', 'workerThinkingDepth'):
        declaration = CONVERSATION_SETTINGS_CONTRACT['keys'][key]
        assert declaration['author'] == 'server'
        assert 'lib/conversations/project_coordination.py' in declaration['owners']


def test_fast_tier_and_reviewer_role_resolve_owner_configured_models_with_fallback(task):
    task.dispatch.settings.update(model='coord-model', workerModel='standard-worker')
    _issue(task)
    # Without fastWorkerModel / reviewerModel configured, both fall back to workerModel.
    assert resolve_worker_model(task.dispatch, task.value, tier='fast') == 'standard-worker'
    assert resolve_worker_model(task.dispatch, task.value, role='reviewer') == 'standard-worker'
    task.dispatch.settings.update(fastWorkerModel='fast-worker', reviewerModel='audit-reviewer')
    assert resolve_worker_model(task.dispatch, task.value, tier='standard') == 'standard-worker'
    assert resolve_worker_model(task.dispatch, task.value, tier='fast') == 'fast-worker'
    assert resolve_worker_model(task.dispatch, task.value, role='reviewer') == 'audit-reviewer'
    # Reviewer role wins over tier when resolving review-loop delegates.
    assert resolve_worker_model(task.dispatch, task.value, tier='fast', role='reviewer') == 'audit-reviewer'


def test_set_worker_policy_validates_and_persists_tiers_and_thinking_depth(monkeypatch):
    from lib.conversations.project_coordination import ProjectCoordinationRepository
    from lib.conversations import settings_store
    settings = {'projectPath': '/work/project'}

    class Store:
        def __call__(self, **kwargs):
            return self

        def query(self, operation, payload):
            return {'value': {'user_id': OWNER, 'projectPath': '/work/project',
                              'conversationId': 'coordinator'}, 'version': 1}

    class Conversations:
        def get(self, conversation_id, *, user_id, include_messages):
            return SimpleNamespace(metadata={'settings': dict(settings)})

    def update(conversation_id, mutate, *, user_id):
        mutate(settings)
        return settings

    monkeypatch.setattr(settings_store, 'update_conversation_settings', update)
    monkeypatch.setattr(delegation, 'admit_worker_model',
                        lambda owner, model, *, tenant_id=None, field='workerModel': model.strip())
    repository = ProjectCoordinationRepository(OWNER, client=Store(), conversations=Conversations())
    updated = repository.set_worker_policy(
        '/work/project',
        worker_model='std-model',
        fast_worker_model='fast-model',
        reviewer_model='rev-model',
        worker_thinking_depth='medium',
    )
    assert updated['workerModel'] == 'std-model'
    assert updated['fastWorkerModel'] == 'fast-model'
    assert updated['reviewerModel'] == 'rev-model'
    assert updated['workerThinkingDepth'] == 'medium'
    with pytest.raises(ValueError, match='workerThinkingDepth'):
        repository.set_worker_policy('/work/project', worker_thinking_depth='invalid-depth')
    cleared = repository.set_worker_policy(
        '/work/project', fast_worker_model=None, reviewer_model=None, worker_thinking_depth=None)
    assert cleared['workerModel'] == 'std-model'
    assert cleared['fastWorkerModel'] == ''
    assert cleared['reviewerModel'] == ''
    assert cleared['workerThinkingDepth'] == ''
