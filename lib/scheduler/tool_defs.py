"""lib/scheduler/tool_defs.py — Single-path Rust LLM tool schema definitions and projections."""

from __future__ import annotations

from lib.tools.wire_schema import canonicalize_tool_definition

from ._rust_bridge import call as _rust_call

SCHEDULABLE_TASK_TYPES = ('command', 'python', 'prompt', 'agent')
TOOL_UPDATABLE_FIELDS = ('name', 'schedule', 'command', 'task_type', 'description', 'max_runtime')
PROJECT_WAKE_TYPE = 'project_wake'
ROLE_CODE_TASK_TYPES = ('command', 'python')
ROLE_CREATE_TASK_TYPES = (PROJECT_WAKE_TYPE, 'prompt', *ROLE_CODE_TASK_TYPES)
ROLE_SCHEDULER_TOOL_NAMES = frozenset({'schedule_create', 'schedule_list', 'schedule_manage'})
CREATOR_GRANT_KEY = 'creatorGrant'
OWNER_PAUSE_KEY = 'ownerPaused'
ROLE_MANAGE_ACTIONS = ('disable', 'enable', 'delete', 'run', 'update', 'log')
ROLE_UPDATABLE_FIELDS = ('name', 'schedule', 'description')
DELEGATED_MANAGE_ACTIONS = ('disable', 'enable')

_SCHEMAS = _rust_call('tool_defs.all', {})

SCHEDULE_TOOL_CREATE = canonicalize_tool_definition(_SCHEMAS['SCHEDULE_TOOL_CREATE'])
SCHEDULE_TOOL_LIST = canonicalize_tool_definition(_SCHEMAS['SCHEDULE_TOOL_LIST'])
SCHEDULE_TOOL_MANAGE = canonicalize_tool_definition(_SCHEMAS['SCHEDULE_TOOL_MANAGE'])
AWAIT_TASK_TOOL = canonicalize_tool_definition(_SCHEMAS['AWAIT_TASK_TOOL'])
TIMER_TOOL_CREATE = canonicalize_tool_definition(_SCHEMAS['TIMER_TOOL_CREATE'])
TIMER_TOOL_MANAGE = canonicalize_tool_definition(_SCHEMAS['TIMER_TOOL_MANAGE'])

SCHEDULER_TOOLS = [
    SCHEDULE_TOOL_CREATE,
    SCHEDULE_TOOL_LIST,
    SCHEDULE_TOOL_MANAGE,
    TIMER_TOOL_CREATE,
    TIMER_TOOL_MANAGE,
]

SCHEDULER_TOOL_NAMES = {
    'schedule_create',
    'schedule_list',
    'schedule_manage',
    'await_task',
    'timer_create',
    'timer_manage',
}

_PROJECTION_CFG_KEYS = (
    '_executableToolCatalog',
    '_toolContractDocumentsByName',
    '_toolNamespaceByName',
    '_executableToolNamespaceByName',
    '_toolDiscoveryPolicyByName',
    '_toolScriptSafeByName',
    '_executableToolSearchTextByName',
    '_requiredDirectToolNames',
)


def role_scheduler_tools(role, *, code_execution=False):
    """The scheduler schemas a project role sees, by name."""
    owner_delegation_schema = None
    if role == 'router':
        from lib.router.contract import schema
        owner_delegation_schema = schema('ownerDelegationAuthority')
    raw = _rust_call('tool_defs.role_tools', {
        'role': role,
        'code_execution': bool(code_execution),
        'owner_delegation_schema': owner_delegation_schema,
    })
    return {name: canonicalize_tool_definition(defn) for name, defn in raw.items()}


def project_role_scheduler_surface(cfg, tools, *, role):
    """Replace the scheduler family with a project role's projection."""
    owner_delegation_schema = None
    if role == 'router':
        from lib.router.contract import schema
        owner_delegation_schema = schema('ownerDelegationAuthority')
    subset_cfg = {k: cfg[k] for k in _PROJECTION_CFG_KEYS if k in cfg}
    projected = _rust_call('tool_defs.project_role_surface', {
        'cfg': subset_cfg,
        'tools': list(tools or []),
        'role': role,
        'owner_delegation_schema': owner_delegation_schema,
    })
    for key, value in (projected.get('cfg_updates') or {}).items():
        if key == '_executableToolCatalog' and isinstance(value, list):
            cfg[key] = [canonicalize_tool_definition(t) if isinstance(t, dict) else t for t in value]
        else:
            cfg[key] = value
    return [canonicalize_tool_definition(t) if isinstance(t, dict) else t for t in projected['tools']]


def schedule_tools_without_current_conversation(tools, *, reason):
    """Describe scheduler tools for a task that owns no conversation turn."""
    raw = _rust_call('tool_defs.without_current_conversation', {
        'tools': list(tools or []),
        'reason': reason,
    })
    return [canonicalize_tool_definition(t) if isinstance(t, dict) else t for t in raw]


__all__ = [
    'SCHEDULE_TOOL_CREATE', 'SCHEDULE_TOOL_LIST', 'SCHEDULE_TOOL_MANAGE',
    'AWAIT_TASK_TOOL', 'TIMER_TOOL_CREATE', 'TIMER_TOOL_MANAGE',
    'SCHEDULER_TOOLS', 'SCHEDULER_TOOL_NAMES', 'PROJECT_WAKE_TYPE',
    'ROLE_CODE_TASK_TYPES', 'ROLE_CREATE_TASK_TYPES', 'ROLE_SCHEDULER_TOOL_NAMES', 'CREATOR_GRANT_KEY',
    'OWNER_PAUSE_KEY',
    'ROLE_MANAGE_ACTIONS', 'ROLE_UPDATABLE_FIELDS', 'DELEGATED_MANAGE_ACTIONS',
    'project_role_scheduler_surface', 'role_scheduler_tools',
    'schedule_tools_without_current_conversation',
]
