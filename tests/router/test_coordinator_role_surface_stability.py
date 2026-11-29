"""A conversation's role tool surface is fixed by its binding, not by the
Turn's execution checkout.

Workspace binding rewrites ``projectPath`` to an isolated checkout and adds
``canonicalProjectPath``. A Turn config that carries only the checkout (a
resumed/continued config, or any direct assembler caller) made
``coordinator_scope`` look the binding up at the checkout, miss it, and drop
the whole role family — the same conversation, model and capabilities getting
a different ``tools`` array. The role is now resolved once at Turn entry from
the conversation's own project identity and passed to the builder.
"""
from __future__ import annotations

import os
from copy import deepcopy
from types import SimpleNamespace

import pytest

from lib.tasks_pkg.coordinator_policy import coordinator_call_rejection

pytestmark = pytest.mark.unit


def _names(tools):
    return [(tool.get('function') or {}).get('name') for tool in tools or []]


@pytest.fixture
def router(tmp_path, monkeypatch):
    from lib.conversations import project_coordination, repository
    from lib.router.home import router_home_location

    monkeypatch.setattr('lib.router.home.router_home_root',
                        lambda: str(tmp_path / 'router'))
    home = router_home_location(7)
    checkout = tmp_path / 'checkout'
    os.makedirs(home)
    os.makedirs(checkout)
    binding = {'projectPath': home, 'conversationId': 'router',
               'availability': 'available', 'revision': 1}

    def repository_for(owner):
        def read(path):
            if path != home:
                return {'projectPath': path, 'conversationId': '',
                        'availability': 'unbound', 'revision': 0}
            return deepcopy(binding)
        return SimpleNamespace(read=read)

    class Conversations:
        def __init__(self, *args, **kwargs):
            pass

        def get(self, conversation_id, *, user_id, include_messages=False, **kw):
            assert conversation_id == 'router' and user_id == 7
            return SimpleNamespace(metadata={'settings': {'projectPath': home}},
                                   messages=[])

    monkeypatch.setattr(project_coordination, 'ProjectCoordinationRepository',
                        repository_for)
    monkeypatch.setattr(repository, 'ConversationRepository', Conversations)
    return home, str(checkout)


def _assemble(home, project_path, *, extra=None):
    from lib.tasks_pkg.orchestrator._tool_assembly_prep import assemble_round_tools
    task = {'id': 'router-task', 'convId': 'router', '_userId': 7,
            'config': {'projectPath': home, 'memoryEnabled': True,
                       'mcpEnabled': False, 'plugins': [], **(extra or {})},
            'abort_event': None,
            'messages': [{'role': 'user', 'content': '继续'}]}
    cfg = task['config']
    cfg.update(_turnOwnerUserId=7)
    tools, available = assemble_round_tools(cfg, task, {
        'tid': task['id'], 'project_enabled': True, 'project_path': project_path,
        'search_mode': 'off', 'search_enabled': False, 'fetch_enabled': False,
        'code_exec_enabled': True, 'browser_enabled': False,
        'desktop_enabled': False, 'image_gen_enabled': False,
        'model': 'claude-opus-5.5'})
    assert available
    return task, _names(tools)


def test_workspace_checkout_cannot_change_the_role_surface(router):
    home, checkout = router
    _, canonical = _assemble(home, home,
                             extra={'canonicalProjectPath': home})
    _, checkout_only = _assemble(home, checkout,
                                 extra={'projectPath': checkout})
    _, both = _assemble(home, checkout,
                        extra={'projectPath': checkout,
                               'canonicalProjectPath': home})

    assert canonical == checkout_only == both
    assert 'route_to_project' in canonical
    assert 'router_instruction_create' in canonical


def test_turn_entry_binding_is_what_removes_the_switch(router, monkeypatch):
    """Same input, resolved the old way (Turn path only), loses the role."""
    home, checkout = router
    from lib.tasks_pkg import coordinator_policy
    task, resolved = _assemble(home, checkout, extra={'projectPath': checkout})

    monkeypatch.setattr(coordinator_policy, 'conversation_project_path',
                        lambda task, owner: None)
    _, turn_path_only = _assemble(home, checkout,
                                  extra={'projectPath': checkout})
    assert 'route_to_project' not in turn_path_only
    assert set(turn_path_only) != set(resolved)
    # The old lookup's input really is unbound: only the conversation names home.
    from lib.conversations.project_coordination import ProjectCoordinationRepository
    assert ProjectCoordinationRepository(7).read(checkout)['conversationId'] == ''
    assert ProjectCoordinationRepository(7).read(home)['conversationId'] == 'router'
    # Permission semantics are unchanged: same ceiling, same denials.
    assert coordinator_call_rejection(task, 'route_to_project', {}, checkout) is None
    assert 'dispatch-only' in coordinator_call_rejection(task, 'run_command', {}, checkout)