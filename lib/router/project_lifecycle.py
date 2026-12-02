"""Projects and their Project Routers: one operation for the UI and Global Router (Rust cutover)."""
from __future__ import annotations

from collections.abc import Mapping
import os

from lib.channels._rust_bridge import call as _rust
from lib.conversations.folders import FolderRepository, owner_folders, validate_folder_updates
from lib.conversations.project_identity import normalize_project_path
from lib.identity import require_user_id
from lib.log import get_logger
from lib.storage.errors import StorageError

from .contract import validate

logger = get_logger(__name__)

DELEGATION_SCOPE = 'project_lifecycle'
_WORKSPACE_SETTINGS = frozenset({'projectPath', 'projectPaths', 'readOnlyPaths', 'folderId'})
_BINDING_FIELDS = ('projectPath', 'conversationId', 'revision', 'availability')
_UNCHANGED = object()


def router_setting_keys() -> frozenset:
    from lib.conversation_sync.settings_policy import CONVERSATION_SETTINGS_CONTRACT
    return frozenset(key for key, spec in CONVERSATION_SETTINGS_CONTRACT['keys'].items()
                     if spec.get('author') == 'composer') - _WORKSPACE_SETTINGS


def _thinking_depths() -> frozenset:
    from lib.agent_core.run_contract import THINKING_DEPTHS
    return THINKING_DEPTHS | {'off', ''}


class ProjectLifecycle:
    """One owner's projects (folder presets) and the Project Router of each primary root."""

    def __init__(self, user_id: int, *, folders: FolderRepository | None = None):
        self.user_id = require_user_id(user_id, context='project lifecycle')
        self.folders = folders or owner_folders()

    def list(self) -> list[dict]:
        return [self._view(folder) for folder in self.folders.list(self.user_id)]

    def get(self, folder_id: str) -> dict:
        folder = self.folders.get(self.user_id, folder_id)
        if folder is None:
            raise ValueError(f'Project {folder_id} does not exist; list the projects to find its id')
        return self._view(folder)

    def read_router(self, path: str) -> dict:
        from lib.conversations.project_coordination import ProjectCoordinationRepository
        bindings = ProjectCoordinationRepository(self.user_id)
        binding = bindings.read(path)
        view = {key: binding[key] for key in _BINDING_FIELDS}
        if binding['availability'] == 'available':
            from lib.conversations.repository import ConversationRepository
            target = ConversationRepository().get(binding['conversationId'], user_id=self.user_id,
                                                  include_messages=False)
            stored = (target.metadata.get('settings') if target is not None else None) or {}
            view['settings'] = {key: stored[key] for key in sorted(router_setting_keys()) if key in stored}
            view.update(bindings.worker_policy_settings(path))
        return view

    def _binding(self, path: str) -> dict:
        from lib.conversations.project_coordination import ProjectCoordinationRepository
        binding = ProjectCoordinationRepository(self.user_id).read(path)
        return {key: binding[key] for key in _BINDING_FIELDS}

    def _view(self, folder: dict) -> dict:
        path = folder.get('projectPath') or ''
        return {**folder, 'coordinator': self._binding(path) if path else None}

    def ensure_router(self, path: str, *, folder_id: str | None = None,
                      config: Mapping | None = None) -> tuple[dict, bool]:
        from lib.router.forwarding import _ensure_project_router
        return _ensure_project_router(self.user_id, normalize_project_path(path), config or {},
                                      folder_id=folder_id)

    def save_project(self, fields: Mapping) -> dict:
        folder = self.folders.create(self.user_id, dict(fields))
        return {'project': folder, **self._ensure_saved(folder)}

    def update_project(self, folder_id: str, fields: Mapping) -> dict | None:
        folder = self.folders.update(self.user_id, folder_id, dict(fields))
        if folder is None:
            return None
        if 'projectPaths' not in fields and 'projectPath' not in fields:
            return {'project': folder, 'coordinator': None, 'coordinator_deferred': None}
        return {'project': folder, **self._ensure_saved(folder)}

    def _ensure_saved(self, folder: dict) -> dict:
        path = folder['projectPath']
        if not path:
            return {'coordinator': None, 'coordinator_deferred': None}
        try:
            binding, created = self.ensure_router(path, folder_id=folder['id'])
        except StorageError as error:
            logger.warning('[Project] Project Router provisioning deferred for %s: %s', path, error)
            return {'coordinator': None, 'coordinator_deferred': f'{type(error).__name__}: {error}'}
        return {'coordinator': {**{key: binding[key] for key in _BINDING_FIELDS}, 'created': created},
                'coordinator_deferred': None}

    def create_coordinator(self, path: str, *, folder_id: str, expected_revision,
                           command_id: str) -> dict:
        if not isinstance(command_id, str) or not 1 <= len(command_id) <= 256:
            raise ValueError('Idempotency-Key is required')
        binding, created = self.ensure_router(path, folder_id=folder_id)
        if created:
            return binding
        from lib.conversations.project_coordination import ProjectCoordinationRepository
        return ProjectCoordinationRepository(self.user_id).create(
            path, folder_id=folder_id, expected_revision=expected_revision, command_id=command_id)

    def create(self, *, parent: str, folder_name: str, name: str | None = None,
               color: str = '') -> dict:
        from lib.project_mod.tools import create_directory
        folder_name = folder_name.strip()
        path = os.path.join(os.path.abspath(os.path.expanduser(parent)), folder_name)
        fields = {'name': (name or folder_name).strip(), 'color': color, 'projectPaths': [path]}
        validate_folder_updates(fields, creating=True)
        created = create_directory(parent, folder_name)
        if created.get('error'):
            raise ValueError(created['error'])
        return self.save_project({**fields, 'projectPaths': [created['path']]})

    def register(self, *, path: str, name: str | None = None, color: str = '') -> dict:
        if not os.path.isdir(path):
            raise ValueError(f'Directory not found: {path}')
        title = (name or os.path.basename(path.rstrip(os.sep)) or path).strip()
        return self.save_project({'name': title, 'color': color, 'projectPaths': [path]})

    def settings_patch(self, settings: Mapping, *, tenant_id: str | None = None) -> dict:
        res = _rust('router.misc.lifecycle.validate_settings_patch', {
            'settings': dict(settings),
            'allowed': sorted(router_setting_keys()),
            'thinking_depths': sorted(_thinking_depths()),
        })
        patch = res['patch']
        if res['admit_model']:
            from lib.project_dispatch.delegation import admit_worker_model
            patch['model'] = admit_worker_model(self.user_id, res['admit_model'], tenant_id=tenant_id,
                                                field='model')
        return patch

    def configure_router(self, path: str, *, settings: Mapping | None = None, worker_model=_UNCHANGED,
                         fast_worker_model=_UNCHANGED, reviewer_model=_UNCHANGED,
                         worker_thinking_depth=_UNCHANGED,
                         tenant_id: str | None = None, config: Mapping | None = None) -> dict:
        patch = self.settings_patch(settings or {}, tenant_id=tenant_id)
        binding, created = self.ensure_router(path, config=config)
        if patch:
            from lib.conv_config import resolve_conv_settings
            from lib.conversation_sync.settings_policy import public_conversation_settings
            from lib.conversations.settings_store import update_conversation_settings

            def apply(stored):
                merged = {**public_conversation_settings(stored), **patch}
                stored.update(public_conversation_settings(resolve_conv_settings(conv_settings=merged)))

            if update_conversation_settings(binding['conversationId'], apply, user_id=self.user_id) is None:
                raise PermissionError('The Project Router conversation is unavailable')
        policy_updates = {}
        for key, val in (('worker_model', worker_model), ('fast_worker_model', fast_worker_model),
                         ('reviewer_model', reviewer_model), ('worker_thinking_depth', worker_thinking_depth)):
            if val is not _UNCHANGED:
                policy_updates[key] = val or None
        if policy_updates:
            from lib.conversations.project_coordination import ProjectCoordinationRepository
            ProjectCoordinationRepository(self.user_id).set_worker_policy(
                path, tenant_id=tenant_id, **policy_updates)
        return {**self.read_router(path), 'created': created}


def _lifecycle(owner: int) -> ProjectLifecycle:
    return ProjectLifecycle(owner)


def _target(action: str, *, path: str = '', folder_id: str = '') -> dict:
    target = {'kind': 'project', 'action': action}
    if path:
        target['path'] = path
    if folder_id:
        target['folderId'] = folder_id
    return target


def _saved(result: dict) -> dict:
    return {**result, 'next_step': _rust('router.misc.lifecycle.saved_next_step', {'result': result})['next_step']}


def _projects_at(lifecycle: ProjectLifecycle, path: str) -> dict:
    root = normalize_project_path(path)
    return {'projects': [project for project in lifecycle.list()
                         if normalize_project_path(project['projectPath'] or '') == root],
            'coordinator': lifecycle.read_router(path)}


def _updated(lifecycle: ProjectLifecycle, folder_id: str, fields: dict) -> dict:
    result = lifecycle.update_project(folder_id, fields)
    if result is None:
        raise ValueError(f'Project {folder_id} does not exist; list the projects to find its id')
    path = result['project']['projectPath']
    if result['coordinator'] is None and path and not result['coordinator_deferred']:
        result['coordinator'] = lifecycle.read_router(path)
    return {**result, 'next_step': 'Saved. New conversations in this project start with these defaults; '
                                   'existing conversations keep their own workspace.'}


def _write(task: dict, scope: dict, arguments: dict, lifecycle: ProjectLifecycle):
    from .forwarding import _target_project
    action = arguments['action']
    if action == 'create':
        parent, folder_name = arguments.get('parent'), arguments.get('folder_name')
        if not parent or not folder_name:
            raise ValueError('create needs parent (an existing directory) and folder_name (the new folder); '
                             'add an existing directory with register')
        path = os.path.join(os.path.abspath(os.path.expanduser(parent)), folder_name.strip())
        return (_target(action, path=path),
                lambda: _saved(lifecycle.create(parent=parent, folder_name=folder_name,
                                                name=arguments.get('name'), color=arguments.get('color', ''))),
                lambda: _projects_at(lifecycle, path))
    if action == 'register':
        if not arguments.get('project_path'):
            raise ValueError('register needs project_path, an existing directory')
        path = _target_project(scope, arguments['project_path'])
        return (_target(action, path=path),
                lambda: _saved(lifecycle.register(path=path, name=arguments.get('name'),
                                                  color=arguments.get('color', ''))),
                lambda: _projects_at(lifecycle, path))
    if action == 'update_defaults':
        folder_id, defaults = arguments.get('folder_id'), arguments.get('defaults')
        if not folder_id or not defaults:
            raise ValueError('update_defaults needs folder_id (from list) and defaults')
        project = lifecycle.get(folder_id)
        fields = dict(defaults)
        if 'expected_revision' in arguments:
            fields['expectedRevision'] = arguments['expected_revision']
        return (_target(action, path=project['projectPath'], folder_id=folder_id),
                lambda: _updated(lifecycle, folder_id, fields),
                lambda: {'project': lifecycle.get(folder_id)})
    if not arguments.get('project_path'):
        raise ValueError('configure_router needs project_path')
    path = _target_project(scope, arguments['project_path'])
    from lib.identity import PrincipalContext
    tenant = PrincipalContext.from_payload(task.get('_principalContext') or {}).tenant_id
    options = {'settings': arguments.get('settings') or {}, 'tenant_id': tenant,
               'config': task.get('config') or {}}
    lifecycle.settings_patch(options['settings'], tenant_id=tenant)
    for arg_name, field_name in (('worker_model', None), ('fast_worker_model', 'fastWorkerModel'),
                                 ('reviewer_model', 'reviewerModel')):
        if arg_name in arguments:
            options[arg_name] = arguments[arg_name]
            if arguments[arg_name]:
                from lib.project_dispatch.delegation import admit_worker_model
                kw = {'field': field_name} if field_name else {}
                admit_worker_model(lifecycle.user_id, arguments[arg_name], tenant_id=tenant, **kw)
    if 'worker_thinking_depth' in arguments:
        depth = arguments['worker_thinking_depth']
        if depth not in _thinking_depths():
            raise ValueError(f'worker_thinking_depth must be one of '
                             f'{", ".join(sorted(_thinking_depths() - {""}))}, or empty to inherit')
        options['worker_thinking_depth'] = depth
    return (_target(action, path=path),
            lambda: {'coordinator': lifecycle.configure_router(path, **options),
                     'next_step': 'Applied; the Project Router uses these settings from its next turn.'},
            lambda: {'coordinator': lifecycle.read_router(path)})


def router_project(task: dict, scope: dict, arguments: dict) -> dict:
    from .forwarding import _target_project
    arguments = validate(dict(arguments), 'routerProject')
    action = arguments['action']
    lifecycle = _lifecycle(scope['user_id'])
    if action == 'list':
        return {'projects': lifecycle.list()}
    if action == 'get':
        if arguments.get('folder_id'):
            project = lifecycle.get(arguments['folder_id'])
            path = project['projectPath']
            return {'project': project, 'coordinator': lifecycle.read_router(path) if path else None}
        if not arguments.get('project_path'):
            raise ValueError('get needs folder_id (a project from list) or project_path')
        return {'coordinator': lifecycle.read_router(_target_project(scope, arguments['project_path']))}
    target, effect, read_back = _write(task, scope, arguments, lifecycle)
    started = []

    def act():
        started.append(True)
        return effect()

    from .owner_delegation import delegated_action
    try:
        result, action_id = delegated_action(task, scope, arguments, scope_name=DELEGATION_SCOPE,
                                             target=target, action=act)
    except StorageError as error:
        if started:
            error.execution_started = None
            error.recovery = ('Storage failed while the change ran; read router_project(action=get or list) '
                              'and repeat it with a new idempotency_key only if it is still needed.')
        raise
    if result.get('replayed'):
        status = result.get('status')
        result = {**read_back(), 'replayed': True, 'action_status': status,
                  'interrupted': result.get('interrupted', False), 'code': result.get('code'),
                  'detail': result.get('detail'),
                  'next_step': (f'This idempotency_key already ran ({status}); nothing was done again and '
                                'the current state is shown. A new change needs a new idempotency_key.')}
    return {**result, 'owner_delegation_action_id': action_id}


__all__ = ['DELEGATION_SCOPE', 'ProjectLifecycle', 'router_project', 'router_setting_keys']
