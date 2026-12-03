"""Discoverable native rich response tools and scoped image publication hooks."""
import json

from functools import lru_cache
from pathlib import Path

from lib.log import get_logger
from lib.tools import _rust_bridge as _bridge

logger = get_logger(__name__)

NAMES = frozenset({'publish_response_asset', 'publish_response_file', 'publish_rich_response'})


@lru_cache(maxsize=1)
def _rich_tools_bytes() -> str:
    raw = json.loads((Path(__file__).resolve().parents[2] / 'contracts/rich_response_v1.schema.json').read_text())
    return json.dumps(_bridge.call('rich_response_build_tools', {'raw_schema': raw}), separators=(',', ':'))


def _payload_schema():
    return json.loads(_rich_tools_bytes())[2]['function']['parameters']['properties']['payload']


def build_tools(ctx):
    if not ctx.durable_state_available or not ctx.owner_user_id or not ctx.conv_id:
        return []
    return json.loads(_rich_tools_bytes())


def build_spec():
    """One declaration shared by live assembly and the inventory projection."""
    from lib.tools.registry._spec import spec_from_descriptor
    desc = next(d for d in _bridge.call('registry_builtin_specs', {}) if d['key'] == 'rich_response')
    return spec_from_descriptor(desc, build_tools, handler=handle)


def task_roots(task, project_path):
    from lib.tasks_pkg.workspace_delivery import ensure_execution_roots
    from lib.project_mod.config import build_root_policy
    config = task.get('config') or {}
    policy = ensure_execution_roots(task) or task.get('_workspaceRootPolicy')
    if policy is None:
        primary = config.get('projectPath')
        if not primary or not project_path or Path(primary).absolute() != Path(project_path).absolute():
            raise PermissionError('Verified task project roots required')
        policy = build_root_policy(primary, config.get('projectPaths'), config.get('readOnlyPaths'))
    return [state['path'] for state in policy['roots'].values()]


def publish_for_task(task, path, alt, project_path):

    from lib.desktop.remote import remote_worktree_binding
    if remote_worktree_binding(task.get('config') or {}):
        raise PermissionError('Remote worktree image must be explicitly transferred to server staging before publication')
    from lib.response_assets import publish_asset
    from lib.tasks_pkg.manager._registry import task_user_id
    from lib.tasks_pkg.workspace_delivery import route_project_tool_args
    path = route_project_tool_args(task, 'read_files', {'path': path})['path']
    return publish_asset(path, alt, conv_id=task.get('convId'), user_id=task_user_id(task),
                         roots=task_roots(task, project_path), task_id=task.get('id', ''))


def publish_file_for_task(task, path, title, project_path):
    """Explicit publication borrows read authority; it never expands roots."""
    from lib.desktop.remote import remote_worktree_binding
    if remote_worktree_binding(task.get('config') or {}):
        raise PermissionError('Remote worktree file must be explicitly transferred to the server before publication')
    from lib.artifacts.response_files import publish_file
    from lib.tasks_pkg.manager._registry import task_user_id
    from lib.tasks_pkg.workspace_delivery import route_project_tool_args
    path = route_project_tool_args(task, 'read_files', {'path': path})['path']
    abort_event = task.get('abort_event')
    return publish_file(path, title, conv_id=task.get('convId'), user_id=task_user_id(task),
                        roots=task_roots(task, project_path), task_id=task.get('id', ''),
                        cancelled=lambda: bool(task.get('aborted') or (abort_event and abort_event.is_set())))


def image_posthook(task, fn_name, fn_args, project_path, result):
    """Never parse tool/shell output. Only named read/write inputs are candidates."""
    if fn_name not in ('read_files', 'write_file') or not project_path:
        return []
    if isinstance(result, str) and (result.startswith('Error:') or 'refused' in result[:150].lower()):
        return []
    paths = [item.get('path') for item in fn_args.get('reads', [])] if fn_args.get('reads') else [fn_args.get('path')]
    assets = []
    for path in paths[:20]:
        if not isinstance(path, str) or Path(path).suffix.lower() not in ('.png', '.jpg', '.jpeg', '.webp', '.gif'):
            continue
        try:
            assets.append(publish_for_task(task, path, Path(path).name, project_path))
        except Exception as diagnostic_error:
            # Supplementary publication never changes an underlying read/write verdict.
            logger.debug('image_posthook failure handled: %s', type(diagnostic_error).__name__)
            continue
    return assets


def _hint_deliverable(task, project_path):
    """The published artifact is a deliverable of this conversation; the hint never changes the receipt."""
    from lib.conversations.lead_deliverables import notify
    from lib.tasks_pkg.manager._registry import task_user_id
    try:
        owner = task_user_id(task)
    except Exception:
        logger.debug('deliverable owner unavailable for task %s', task.get('id'), exc_info=True)
        return
    notify(owner, task.get('convId') or '', project_path or '')


def handle(task, tc, fn_name, tc_id, fn_args, rn, round_entry, cfg, project_path,
           project_enabled, all_tools=None):
    from lib.tasks_pkg.executor import _finalize_tool_round
    from lib.tasks_pkg.manager._registry import task_user_id
    from lib.response_assets import publish_rich
    from lib.artifacts.core import public_meta
    meta = {'toolName': fn_name, 'source': 'RichResponse', 'url': ''}
    try:
        if fn_name == 'publish_response_asset':
            result = publish_for_task(task, fn_args['path'], fn_args['alt'], project_path)
            meta['responseAssets'] = [result]

        elif fn_name == 'publish_response_file':
            result = publish_file_for_task(task, fn_args['path'], fn_args.get('title', ''), project_path)
            meta.update(artifactId=result['id'], artifactFormat=result['format'], responseFile=result)
            from lib.artifacts.events import emit_artifact_event
            emit_artifact_event(task, result['artifact'])
            _hint_deliverable(task, project_path)
        else:
            artifact = publish_rich(fn_args['payload'], conv_id=task.get('convId'),
                                    user_id=task_user_id(task), task_id=task.get('id', ''))
            receipt = {key: value for key, value in public_meta(artifact).items() if key not in ('content', 'meta')}
            result = {'artifact': receipt, 'richResponse': fn_args['payload']}
            meta.update(artifactId=artifact['id'], artifactFormat='rich', richResponse=fn_args['payload'])

            from lib.artifacts.events import emit_artifact_event
            emit_artifact_event(task, artifact)
            _hint_deliverable(task, project_path)
        content = json.dumps(result, ensure_ascii=False)
        _finalize_tool_round(task, rn, round_entry, [meta])
    except Exception as exc:
        content = 'Error: Response publication unavailable (' + type(exc).__name__ + '). Check supported file types, owned references, schema v1, and verified project roots.'
        meta['snippet'] = content
        _finalize_tool_round(task, rn, round_entry, [meta], status='error')
    return tc_id, content, False
