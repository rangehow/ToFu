"""Model-visible dispatch-only Coordinator tools (pure-Rust backed)."""

from lib.conversations.coordinator_reports import CONTRACT as _REPORT_CONTRACT
from lib.conversations.project_messages import CONTRACT as _MESSAGE_CONTRACT
from lib.openapi import inline_schema_definition
from lib.project_dispatch.contract import schema as _dispatch_schema
from lib.router.contract import schema as _router_schema
from lib.router.contract import tool_arguments as _router_arguments
from lib.tools import _rust_bridge as _bridge

_report = _REPORT_CONTRACT['$defs']['reportRequest']
_progress = inline_schema_definition(_REPORT_CONTRACT, 'progressToolCall')['properties']
_progress_source = _REPORT_CONTRACT['$defs']['progressToolCall']['properties']
_progress = {
    key: value for key, value in _progress.items()
    if not _progress_source[key].get('x-model-hidden')
}
for _field in ('summary', 'tasks', 'remove_titles', 'read'):
    _progress[_field]['description'] = _progress_source[_field]['description']

_leads = _MESSAGE_CONTRACT['$defs']['leadsRequest']
_DISPATCH_DEF_NAMES = (
    'getProjectWorkers', 'cancelProjectWork', 'finishProjectRequest',
    'requestUserDecision', 'coordinatorReviewRequest', 'delegateRequest',
    'awaitWorkersRequest',
)
_ROUTER_DEF_NAMES = (
    'restartServer', 'projectRepair',
    'routeToProject', 'getRouterProjects', 'instructionCreate',
    'instructionList', 'instructionCancel', 'routerPortfolio',
    'ownerSettings', 'broadcastProjectMessage', 'routerProject',
    'watchdogSnapshot', 'watchdogResolveSignals', 'watchdogScheduleRecheck',
    'watchdogMessage', 'watchdogNotifyRouter', 'watchdogReviewRequest',
    'watchdogResumeStalledContinuation',
)

_CATALOG = _bridge.call(
    'tool_catalog_coordinator',
    {
        'request_brief_schema': _dispatch_schema('request')['properties']['brief'],
        'lead_attachments_schema': _dispatch_schema('leadAttachmentReferences'),
        'owner_delegation_schema': _router_schema('ownerDelegationAuthority'),
        'report_properties': _report['properties'],
        'report_required': _report['required'],
        'report_file_path_max_length': _REPORT_CONTRACT['$defs']['reportFile']['properties']['path']['maxLength'],
        'progress_text_schema': inline_schema_definition(_REPORT_CONTRACT, 'progressText'),
        'progress_properties': _progress,
        'dispatch_schemas': {name: _dispatch_schema(name) for name in _DISPATCH_DEF_NAMES},
        'leads_properties': _leads['properties'],
        'leads_required': _leads['required'],
        'router_schemas': {name: _router_arguments(name) for name in _ROUTER_DEF_NAMES},
    },
)

COORDINATOR_TOOLS = _CATALOG['COORDINATOR_TOOLS']
COORDINATOR_TOOL_NAMES = frozenset(_CATALOG['COORDINATOR_TOOL_NAMES'])
AWAIT_PROJECT_WORKERS_TOOL = _CATALOG['AWAIT_PROJECT_WORKERS_TOOL']
ROUTER_TOOL_SCHEMAS = _CATALOG['ROUTER_TOOL_SCHEMAS']
WATCHDOG_TOOL_SCHEMAS = _CATALOG['WATCHDOG_TOOL_SCHEMAS']
del _CATALOG, _DISPATCH_DEF_NAMES, _ROUTER_DEF_NAMES
