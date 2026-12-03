"""Explicit project coordinator binding backed by Rust domain ops."""
from __future__ import annotations

import time
import uuid
from collections.abc import Mapping

from lib.agent_core.storage_errors import StorageError
from lib.conversations import _rust_bridge as _rb
from lib.conversations.project_identity import normalize_project_path
from lib.conversations.repository import ConversationRepository
from lib.identity import require_user_id
from lib.log import get_logger

logger = get_logger(__name__)
NAMESPACE = 'project.coordination.binding.v1'
WORKER_MODEL_SETTING = 'workerModel'
FAST_WORKER_MODEL_SETTING = 'fastWorkerModel'
REVIEWER_MODEL_SETTING = 'reviewerModel'
WORKER_THINKING_DEPTH_SETTING = 'workerThinkingDepth'
_WORKER_POLICY_UNCHANGED = object()
PROVISION_SETTING = '_coordinatorProvision'


def _valid_worker_thinking_depths() -> frozenset:
    from lib.agent_core.run_contract import THINKING_DEPTHS
    return THINKING_DEPTHS | {'off'}


class ProjectCoordinationRepository:
    def __init__(self, user_id: int, *, client=None, conversations=None):
        self.user_id = require_user_id(user_id, context='project coordination')
        if client is None:
            from lib.storage import get_storage_client
            client = get_storage_client
        self.client = client
        self.conversations = conversations or ConversationRepository(client)

    def _identity(self, path: str) -> tuple[str, str]:
        res = _rb.invoke('project_domain', 'coordination_identity', user_id=int(self.user_id), path=path)
        return res['project_path'], res['key']

    def _record(self, path: str, key: str):
        row = self.client().query('record.get', {'namespace': NAMESPACE, 'key': key})
        if row is not None:
            _rb.invoke('conversations_ext', 'validate_coordination_record',
                row=dict(row) if isinstance(row, Mapping) else row, user_id=int(self.user_id), path=path)
        return row

    def _target_available(self, path: str, conversation_id: str) -> bool:
        target = self.conversations.get(conversation_id, user_id=self.user_id, include_messages=False)
        settings = (target.metadata.get('settings') or {}) if target is not None else None
        return (isinstance(settings, Mapping) and normalize_project_path(settings.get('projectPath') or '') == path
                and not settings.get('archived') and not settings.get('readOnly'))

    def _public(self, path: str, row) -> dict:
        cid = row['value']['conversationId'] if row else ''
        return _rb.invoke('domain_batch2_ops', 'build_coordination_public', path=path, row=row,
                          available=bool(cid and self._target_available(path, cid)))

    def read(self, path: str) -> dict:
        path, key = self._identity(path)
        return self._public(path, self._record(path, key))

    def is_bound(self, path: str) -> bool:
        path, key = self._identity(path)
        row = self._record(path, key)
        return bool(row and row['value']['conversationId'])

    def create(self, path: str, *, folder_id: str, expected_revision: int,
               command_id: str, replace_conversation_id: str | None = None) -> dict:
        path, key = self._identity(path)
        _rb.invoke('conversations_ext', 'validate_coordination_create_args',
            expected_revision=expected_revision, command_id=command_id, folder_id=folder_id)
        cur = self.read(path)
        if replace_conversation_id is not None:
            if cur['conversationId'] != replace_conversation_id or cur['availability'] != 'available' or cur['revision'] != expected_revision:
                raise StorageError('conflict', 'Project coordinator binding changed')
        elif cur['availability'] == 'available' and expected_revision < cur['revision']:
            return cur
        if cur['revision'] != expected_revision:
            raise StorageError('conflict', 'Project coordinator binding changed')
        ident = uuid.uuid4().hex
        cid = 'coordinator-' + ident
        if self.conversations.get(cid, user_id=self.user_id, include_messages=False) is not None:
            raise StorageError('conflict', 'Coordinator creation identity already exists')
        now = int(time.time() * 1000)
        self.client(write=True).command('conversation.create', {
            'conv_id': cid, 'user_id': self.user_id, 'title': 'Project coordinator',
            'created_at': now, 'updated_at': now, 'settings': {'projectPath': path, 'folderId': folder_id},
        }, 'coordinator-create:' + ident)
        return self._write_binding(path, key, cid, expected_revision=expected_revision, command_id='create:' + ident)

    def provision(self, path: str, *, title: str, settings: Mapping | None, command_id: str) -> dict:
        path, key = self._identity(path)
        if not isinstance(title, str) or not title.strip() or len(title) > 160:
            raise ValueError('title must contain 1–160 characters')
        if not isinstance(command_id, str) or not 1 <= len(command_id) <= 256:
            raise ValueError('A provision command id is required')
        cur = self.read(path)
        if cur['availability'] == 'available':
            return cur
        plan = _rb.invoke('domain_batch2_ops', 'prepare_coordination_provision',
            title=title, command_id=command_id, key=key, path=path, revision=int(cur['revision']),
            provision_setting=PROVISION_SETTING, settings=dict(settings or {}))
        cid, ident, marker = plan['conversation_id'], plan['identity'], plan['marker']
        existing = self.conversations.get(cid, user_id=self.user_id, include_messages=False)
        if existing is None:
            self.client(write=True).command('conversation.create', {
                'conv_id': cid, 'user_id': self.user_id, 'title': plan['trimmed_title'],
                'settings': plan['create_settings']}, 'coordinator-provision:' + ident)
            existing = self.conversations.get(cid, user_id=self.user_id, include_messages=False)
        actual = (existing.metadata.get('settings') if existing is not None else None) or {}
        if not isinstance(actual, Mapping) or any(actual.get(n) != v for n, v in marker.items()):
            raise StorageError('conflict', 'Coordinator provision identity is not ours')
        return self._write_binding(path, key, cid, expected_revision=cur['revision'], command_id='provision:' + ident)

    def worker_policy_settings(self, path: str) -> dict:
        binding, settings = self.read(path), None
        if binding['availability'] == 'available':
            target = self.conversations.get(binding['conversationId'], user_id=self.user_id, include_messages=False)
            raw = (target.metadata.get('settings') if target is not None else None) or {}
            settings = dict(raw) if isinstance(raw, Mapping) else None
        return _rb.invoke('conversations_ext', 'extract_worker_policy_settings', settings=settings)

    def worker_model(self, path: str) -> str:
        return self.worker_policy_settings(path)[WORKER_MODEL_SETTING]

    def set_worker_policy(self, path: str, *, worker_model=_WORKER_POLICY_UNCHANGED,
                          fast_worker_model=_WORKER_POLICY_UNCHANGED, reviewer_model=_WORKER_POLICY_UNCHANGED,
                          worker_thinking_depth=_WORKER_POLICY_UNCHANGED, tenant_id: str | None = None) -> dict:
        path, _ = self._identity(path)
        binding = self.read(path)
        if binding['availability'] != 'available':
            raise PermissionError('Coordinator is unavailable')
        updates: dict[str, str | None] = {}
        for field_name, cand in ((WORKER_MODEL_SETTING, worker_model),
                                 (FAST_WORKER_MODEL_SETTING, fast_worker_model),
                                 (REVIEWER_MODEL_SETTING, reviewer_model)):
            if cand is _WORKER_POLICY_UNCHANGED:
                continue
            if cand is None:
                updates[field_name] = None
            else:
                from lib.project_dispatch.delegation import admit_worker_model
                kw = {'tenant_id': tenant_id} if field_name == WORKER_MODEL_SETTING else {'tenant_id': tenant_id, 'field': field_name}
                updates[field_name] = admit_worker_model(self.user_id, cand, **kw)
        if worker_thinking_depth is not _WORKER_POLICY_UNCHANGED:
            updates[WORKER_THINKING_DEPTH_SETTING] = _rb.invoke('domain_batch2_ops', 'validate_worker_thinking_depth',
                candidate=worker_thinking_depth if isinstance(worker_thinking_depth, (str, type(None))) else '',
                valid_depths=sorted(_valid_worker_thinking_depths()))
        from lib.conversations.settings_store import update_conversation_settings
        def apply(s):
            for k, v in updates.items():
                s.pop(k, None) if v is None else s.__setitem__(k, v)
        if updates and update_conversation_settings(binding['conversationId'], apply, user_id=self.user_id) is None:
            raise PermissionError('Coordinator conversation is unavailable')
        return {**self.read(path), **self.worker_policy_settings(path)}

    def set_worker_model(self, path: str, model: str | None, *, tenant_id: str | None = None) -> dict:
        return self.set_worker_policy(path, worker_model=model, tenant_id=tenant_id)

    def bind(self, path: str, conversation_id: str, *, expected_revision: int, command_id: str) -> dict:
        path, key = self._identity(path)
        _rb.invoke('conversations_ext', 'validate_coordination_bind_args',
            conversation_id=conversation_id, expected_revision=expected_revision, command_id=command_id)
        if conversation_id:
            cur = self.read(path)
            if cur['availability'] == 'available' and cur['conversationId'] == conversation_id:
                return cur
            raise ValueError('Create a new coordinator; existing conversations cannot be selected')
        return self._write_binding(path, key, conversation_id, expected_revision=expected_revision, command_id=command_id)

    def _write_binding(self, path: str, key: str, conversation_id: str, *, expected_revision: int, command_id: str) -> dict:
        cmd_id = _rb.invoke('domain_batch2_ops', 'build_binding_receipt_command_id', key=key, command_id=command_id)
        self.client(write=True).command('record.put', {
            'namespace': NAMESPACE, 'key': key,
            'value': {'user_id': self.user_id, 'projectPath': path, 'conversationId': conversation_id},
            'expected_version': expected_revision}, cmd_id)
        return self.read(path)


__all__ = ['PROVISION_SETTING', 'ProjectCoordinationRepository', 'WORKER_MODEL_SETTING', 'prepare_coordinator_role']

_GUIDANCE = _rb.call('project_domain', {'action': 'guidance_constants'})
COORDINATOR_ROLE_GUIDANCE = _GUIDANCE['coordinator_role_guidance']
COORDINATOR_QUESTION_DISCIPLINE = _GUIDANCE['coordinator_question_discipline']
OWNER_TURN_GUIDANCE = _GUIDANCE['owner_turn_guidance']


def _owner_request(path: str, user_id: int, task: dict) -> dict | None:
    from lib.project_dispatch.continuation import current_continuation
    from lib.project_dispatch.delegation import source_for_task
    from lib.project_dispatch.repository import ProjectDispatchRepository
    try:
        if current_continuation(task) is not None:
            return None
        _, source, _ = source_for_task(ProjectDispatchRepository(user_id, path), task)
    except Exception as error:
        logger.debug('[Coordinator] task=%s has no owner request: %s', task.get('id'), error)
        return None
    return source if isinstance(source, dict) and source.get('turnId') else None


def _request_lines(path: str, user_id: int, task: dict, *, router: bool) -> str:
    source = _owner_request(path, user_id, task)
    return _rb.invoke('project_domain', 'coordination_request_lines', source=source, router=bool(router)) if source is not None else ''


def prepare_coordinator_role(path: str, conversation_id: str, *, user_id: int, task: dict | None) -> str:
    from lib.tasks_pkg.invocation import is_child_invocation
    from lib.tasks_pkg.manager import task_user_id
    try:
        owner = task_user_id(task) if task else None
    except (ValueError, PermissionError):
        return ''
    if (not task or is_child_invocation(task) or task.get('_parentTaskId')
            or task.get('_transientRuntime') or task.get('_invocationStorageFree')
            or (task.get('config') or {}).get('_storageFreeRuntime')
            or task.get('convId') != conversation_id or owner != user_id):
        return ''
    binding = ProjectCoordinationRepository(user_id).read(path)
    if binding['availability'] != 'available' or binding['conversationId'] != conversation_id:
        return ''
    from lib.router.watchdog.binding import is_watchdog_location
    if is_watchdog_location(user_id, path):
        from lib.router.watchdog.policy import WATCHDOG_ROLE
        return WATCHDOG_ROLE
    from lib.router.home import is_router_home
    if is_router_home(user_id, path):
        from lib.router.policy import ROUTER_ROLE_ADDENDUM
        return COORDINATOR_ROLE_GUIDANCE + '\n' + ROUTER_ROLE_ADDENDUM + _request_lines(path, user_id, task, router=True)
    return COORDINATOR_ROLE_GUIDANCE + _request_lines(path, user_id, task, router=False)
