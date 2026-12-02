"""Explicit project coordinator binding, not an execution state machine.

Entry points: ProjectCoordinationRepository.read/create/bind, provision (the
Tofu-created Global Router and routed Project Routers, docs/ROUTER.md) and
set_worker_model (R5), plus prepare_coordinator_role. Dependencies: the
owner-scoped ConversationRepository and portable record CAS storage. No
transcripts, task state, worker loops or tool grants are stored here.
"""
from __future__ import annotations

import hashlib
from collections.abc import Mapping

from lib.conversations import _rust_bridge as _rb
from lib.conversations.project_identity import normalize_project_path
from lib.conversations.repository import ConversationRepository
from lib.identity import require_user_id
from lib.agent_core.storage_errors import StorageError
from lib.log import get_logger

logger = get_logger(__name__)

NAMESPACE = 'project.coordination.binding.v1'
# Coordinator conversation settings (contracts/conversation_settings_v1.json):
# owner-authorized Worker model tiers and Worker thinking depth. Absent, Workers
# inherit from the Coordinator (docs/ROUTER.md R5).
WORKER_MODEL_SETTING = 'workerModel'
FAST_WORKER_MODEL_SETTING = 'fastWorkerModel'
REVIEWER_MODEL_SETTING = 'reviewerModel'
WORKER_THINKING_DEPTH_SETTING = 'workerThinkingDepth'
_WORKER_POLICY_UNCHANGED = object()
# Server-internal marker proving a deterministic provisioned identity is ours.
PROVISION_SETTING = '_coordinatorProvision'


def _valid_worker_thinking_depths() -> frozenset:
    from lib.agent_core.run_contract import THINKING_DEPTHS
    return THINKING_DEPTHS | {'off'}


class ProjectCoordinationRepository:
    """One small binding per owner/project; validate the target on every read."""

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
        if row is None:
            return None
        _rb.invoke('conversations_ext', 'validate_coordination_record',
            row=dict(row) if isinstance(row, Mapping) else row, user_id=int(self.user_id), path=path,
        )
        return row

    def _target_available(self, path: str, conversation_id: str) -> bool:
        target = self.conversations.get(conversation_id, user_id=self.user_id,
                                        include_messages=False)
        if target is None:
            return False
        settings = target.metadata.get('settings') or {}
        if not isinstance(settings, Mapping):
            return False
        # Exact project identity only: sibling paths and matching cwd do not grant access.
        return (normalize_project_path(settings.get('projectPath') or '') == path
                and not settings.get('archived') and not settings.get('readOnly'))

    def _public(self, path: str, row) -> dict:
        conversation_id = row['value']['conversationId'] if row else ''
        available = bool(conversation_id and self._target_available(path, conversation_id))
        return {
            'projectPath': path, 'conversationId': conversation_id,
            'revision': int(row['version']) if row else 0,
            'availability': ('available' if available else 'unavailable')
                            if conversation_id else 'unbound',
            'capabilities': {'assign': False, 'sendMessage': False, 'steerSubagent': True},
        }

    def read(self, path: str) -> dict:
        path, key = self._identity(path)
        return self._public(path, self._record(path, key))

    def is_bound(self, path: str) -> bool:
        """Whether ``path`` has a coordination binding (a row get_router_projects pages), whatever its target."""
        path, key = self._identity(path)
        row = self._record(path, key)
        return bool(row and row['value']['conversationId'])

    def create(self, path: str, *, folder_id: str, expected_revision: int,
               command_id: str, replace_conversation_id: str | None = None) -> dict:
        """Create an empty ordinary conversation, then CAS-bind; never execute.

        A current-revision command explicitly replaces even a valid binding.
        A delegated self-replacement also pins the old available conversation.
        Every creation attempt uses a new identity; never adopt an existing chat.
        A failed CAS may leave an ordinary empty conversation, never auto-adopted.
        """
        import time

        import uuid
        path, key = self._identity(path)
        _rb.invoke('conversations_ext', 'validate_coordination_create_args',
            expected_revision=expected_revision, command_id=command_id, folder_id=folder_id,
        )
        current = self.read(path)
        if replace_conversation_id is not None:
            if (current['conversationId'] != replace_conversation_id
                    or current['availability'] != 'available' or current['revision'] != expected_revision):
                raise StorageError('conflict', 'Project coordinator binding changed')
        elif (current['availability'] == 'available'
              and expected_revision < current['revision']):
            return current
        if current['revision'] != expected_revision:
            raise StorageError('conflict', 'Project coordinator binding changed')
        identity = uuid.uuid4().hex
        conversation_id = 'coordinator-' + identity
        if self.conversations.get(conversation_id, user_id=self.user_id,
                                  include_messages=False) is not None:
            raise StorageError('conflict', 'Coordinator creation identity already exists')
        now = int(time.time() * 1000)
        # Never interpret a create error as evidence that an existing target is ours.
        self.client(write=True).command('conversation.create', {
            'conv_id': conversation_id, 'user_id': self.user_id,
            'title': 'Project coordinator', 'created_at': now, 'updated_at': now,
            'settings': {'projectPath': path, 'folderId': folder_id},
        }, 'coordinator-create:' + identity)
        return self._write_binding(path, key, conversation_id,
                                   expected_revision=expected_revision,
                                   command_id='create:' + identity)

    def provision(self, path: str, *, title: str, settings: Mapping | None,
                  command_id: str) -> dict:
        """Create-or-return a coordinator that Tofu itself provisions.

        Human ``create`` mints a fresh identity per attempt. Provisioning (the
        Global Router, a Project Router that route_to_project needs) instead
        derives the identity from owner/project/current revision/command, so
        concurrent or replayed calls converge on one conversation and one
        binding CAS rather than leaving orphan coordinators. An available
        binding is returned unchanged; an unavailable one (archived target) is
        replaced at its current revision. Only a conversation carrying this
        exact provision marker is ever adopted.
        """
        path, key = self._identity(path)
        if not isinstance(title, str) or not title.strip() or len(title) > 160:
            raise ValueError('title must contain 1–160 characters')
        if not isinstance(command_id, str) or not 1 <= len(command_id) <= 256:
            raise ValueError('A provision command id is required')
        current = self.read(path)
        if current['availability'] == 'available':
            return current
        identity = hashlib.sha256(
            f'{key}\0{current["revision"]}\0{command_id}'.encode()).hexdigest()[:32]
        conversation_id = 'coordinator-' + identity
        marker = {'projectPath': path, PROVISION_SETTING: identity}
        existing = self.conversations.get(conversation_id, user_id=self.user_id,
                                          include_messages=False)
        if existing is None:
            # A deterministic payload lets a concurrent provisioner's identical
            # command replay instead of being refused as a reused command id.
            self.client(write=True).command('conversation.create', {
                'conv_id': conversation_id, 'user_id': self.user_id, 'title': title.strip(),
                'settings': {**dict(settings or {}), **marker},
            }, 'coordinator-provision:' + identity)
            existing = self.conversations.get(conversation_id, user_id=self.user_id,
                                              include_messages=False)
        actual = (existing.metadata.get('settings') if existing is not None else None) or {}
        if not isinstance(actual, Mapping) or any(
                actual.get(name) != value for name, value in marker.items()):
            raise StorageError('conflict', 'Coordinator provision identity is not ours')
        return self._write_binding(path, key, conversation_id,
                                   expected_revision=current['revision'],
                                   command_id='provision:' + identity)

    def worker_policy_settings(self, path: str) -> dict:
        """All owner-configured Worker model tiers and thinking depth for ``path`` in one read."""
        binding = self.read(path)
        settings = None
        if binding['availability'] == 'available':
            target = self.conversations.get(binding['conversationId'], user_id=self.user_id,
                                            include_messages=False)
            raw = (target.metadata.get('settings') if target is not None else None) or {}
            settings = dict(raw) if isinstance(raw, Mapping) else None
        return _rb.invoke('conversations_ext', 'extract_worker_policy_settings', settings=settings)

    def worker_model(self, path: str) -> str:
        """The bound coordinator's explicit Worker model, or '' when unset."""
        return self.worker_policy_settings(path)[WORKER_MODEL_SETTING]

    def set_worker_policy(
        self,
        path: str,
        *,
        worker_model=_WORKER_POLICY_UNCHANGED,
        fast_worker_model=_WORKER_POLICY_UNCHANGED,
        reviewer_model=_WORKER_POLICY_UNCHANGED,
        worker_thinking_depth=_WORKER_POLICY_UNCHANGED,
        tenant_id: str | None = None,
    ) -> dict:
        """Owner choice of Worker model tiers and Worker thinking depth; None clears a key.

        Every model passes the owner's ordinary route admission before storage;
        models never write these settings directly.
        """
        path, _ = self._identity(path)
        binding = self.read(path)
        if binding['availability'] != 'available':
            raise PermissionError('Coordinator is unavailable')
        updates: dict[str, str | None] = {}
        model_fields = (
            (WORKER_MODEL_SETTING, worker_model),
            (FAST_WORKER_MODEL_SETTING, fast_worker_model),
            (REVIEWER_MODEL_SETTING, reviewer_model),
        )
        for field_name, candidate in model_fields:
            if candidate is _WORKER_POLICY_UNCHANGED:
                continue
            if candidate is None:
                updates[field_name] = None
            else:
                from lib.project_dispatch.delegation import admit_worker_model
                if field_name == WORKER_MODEL_SETTING:
                    updates[field_name] = admit_worker_model(
                        self.user_id, candidate, tenant_id=tenant_id)
                else:
                    updates[field_name] = admit_worker_model(
                        self.user_id, candidate, tenant_id=tenant_id, field=field_name)
        if worker_thinking_depth is not _WORKER_POLICY_UNCHANGED:
            if worker_thinking_depth is None or worker_thinking_depth == '':
                updates[WORKER_THINKING_DEPTH_SETTING] = None
            else:
                depth = (worker_thinking_depth.strip()
                         if isinstance(worker_thinking_depth, str) else '')
                valid = _valid_worker_thinking_depths()
                if depth not in valid:
                    raise ValueError(
                        f'workerThinkingDepth must be one of {", ".join(sorted(valid))}, '
                        'or null to inherit the Coordinator thinkingDepth')
                updates[WORKER_THINKING_DEPTH_SETTING] = depth
        from lib.conversations.settings_store import update_conversation_settings

        def apply(settings):
            for key, value in updates.items():
                if value is None:
                    settings.pop(key, None)
                else:
                    settings[key] = value

        if updates and update_conversation_settings(
                binding['conversationId'], apply, user_id=self.user_id) is None:
            raise PermissionError('Coordinator conversation is unavailable')
        return {**self.read(path), **self.worker_policy_settings(path)}

    def set_worker_model(self, path: str, model: str | None, *,
                         tenant_id: str | None = None) -> dict:
        """Owner choice of the Workers' model; None restores inheritance.

        The model must pass the owner's ordinary route resolution before it is
        stored. Models never write this setting: no model-facing tool calls it.
        """
        return self.set_worker_policy(path, worker_model=model, tenant_id=tenant_id)

    def bind(self, path: str, conversation_id: str, *, expected_revision: int,
             command_id: str) -> dict:
        path, key = self._identity(path)
        _rb.invoke('conversations_ext', 'validate_coordination_bind_args',
            conversation_id=conversation_id, expected_revision=expected_revision, command_id=command_id,
        )
        if conversation_id:
            current = self.read(path)
            if (current['availability'] == 'available'
                    and current['conversationId'] == conversation_id):
                return current
            raise ValueError('Create a new coordinator; existing conversations cannot be selected')
        return self._write_binding(path, key, conversation_id,
                                   expected_revision=expected_revision, command_id=command_id)

    def _write_binding(self, path: str, key: str, conversation_id: str, *,
                       expected_revision: int, command_id: str) -> dict:
        """CAS mutation shared only by fresh creation and explicit clearing."""
        value = {'user_id': self.user_id, 'projectPath': path,
                 'conversationId': conversation_id}
        # Include scope in the receipt identity; the supplied token is never an authority.
        receipt_key = hashlib.sha256(f'{key}\0{command_id}'.encode()).hexdigest()
        self.client(write=True).command('record.put', {
            'namespace': NAMESPACE, 'key': key, 'value': value,
            'expected_version': expected_revision,
        }, 'project-coordination:' + receipt_key)
        # Re-read current authority: a concurrent newer binding must not be overwritten
        # in the UI by the result of this request or an idempotent replay.
        return self.read(path)


__all__ = ['PROVISION_SETTING', 'ProjectCoordinationRepository', 'WORKER_MODEL_SETTING',
           'prepare_coordinator_role']


# Loaded single-path from Rust (packages/tofu-turn-lifecycle/src/project_domain.rs).
_GUIDANCE = _rb.call('project_domain', {'action': 'guidance_constants'})
COORDINATOR_ROLE_GUIDANCE = _GUIDANCE['coordinator_role_guidance']
COORDINATOR_QUESTION_DISCIPLINE = _GUIDANCE['coordinator_question_discipline']
OWNER_TURN_GUIDANCE = _GUIDANCE['owner_turn_guidance']


def _owner_request(path: str, user_id: int, task: dict) -> dict | None:
    """The owner message this Turn answers (``turnId``, or ``steerId`` when steered), else None."""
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
    if source is None:
        return ''
    return _rb.invoke('project_domain', 'coordination_request_lines', source=source, router=bool(router))


def prepare_coordinator_role(path: str, conversation_id: str, *, user_id: int, task: dict | None) -> str:
    """Behavioral role for a currently bound root; no grants or execution state."""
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
        # The Coordinator role below is a delegation charter; the Watchdog never
        # delegates, so its role replaces it instead of contradicting it.
        from lib.router.watchdog.policy import WATCHDOG_ROLE
        return WATCHDOG_ROLE
    from lib.router.home import is_router_home
    if is_router_home(user_id, path):
        from lib.router.policy import ROUTER_ROLE_ADDENDUM
        return (COORDINATOR_ROLE_GUIDANCE + '\n' + ROUTER_ROLE_ADDENDUM
                + _request_lines(path, user_id, task, router=True))
    return COORDINATOR_ROLE_GUIDANCE + _request_lines(path, user_id, task, router=False)
