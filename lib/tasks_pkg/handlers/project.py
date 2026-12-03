# HOT_PATH
"""Project tool admission, transport routing and final settlement.

The registered handler keeps descriptor scope, project guidance, read/freshness
gates and path restrictions in order. Admitted local I/O and command lifetimes
live in _project_execution; image/write-artifact presentation lives in
_project_presentation. Remote desktop routing retains its separate wire policy.
"""

from __future__ import annotations

import os
import threading
from typing import Any

from lib.log import get_logger, task_log_tag
from lib.tasks_pkg.executor import (
    _build_simple_meta,
    _finalize_tool_round,
    tool_registry,
)
from lib.tasks_pkg.handlers._read_gate import (
    _collect_target_paths,
    check_read_before_edit,
    partition_batch_edits,
)
from lib.tasks_pkg.handlers._write_freshness_gate import (
    check_write_freshness,
    partition_stale_edits,
    record_read_paths,
)
from lib.tasks_pkg.segments import _rust_bridge
from lib.desktop.remote import distributed_workspace_binding, remote_worktree_binding
from lib.tools.meta import build_project_tool_meta
from lib.tools.project import PROJECT_TOOL_NAMES
from lib.tools.result_projection import (
    TOOL_RESULT_PRODUCER_METADATA_KEY,
    TOOL_RESULT_PROJECTION_ITEMS_KEY,
)

logger = get_logger(__name__)


PROJECT_HANDLER_TOOL_NAMES = frozenset(PROJECT_TOOL_NAMES) - {
    'check_background_command', 'kill_background_command',
}


def _record_producer_result_metadata(fn_name, content, round_entry):
    """Carry producer-side omission evidence to the settlement boundary."""
    if fn_name not in ('search_files', 'grep_search') \
            or not isinstance(round_entry, dict):
        return
    from lib.project_mod.read_tools import grep_result_was_truncated

    if grep_result_was_truncated(content):
        round_entry[TOOL_RESULT_PRODUCER_METADATA_KEY] = {
            'status': 'partial',
            'truncated': True,
        }


def _remote_error_text(task, remote, error):
    from lib.desktop.device_waits import offline_hint
    return (f'Error: remote worktree {remote["root"]}: {error}'
            + offline_hint(task, remote['agent_id']))


def _execute_remote_run_command(task, tc_id, fn_args, rn, round_entry,
                                remote):
    """Remote run_command with LIVE output (RWA P4b-2b).

    The bridge stream frames (agent → poll → :func:`lib.desktop.resolve_streams`)
    are fanned into the SAME ``tool_progress`` channel the server-side
    run_command uses (:func:`_make_run_command_progress_cb`), so the chat's
    terminal block renders remote output incrementally with ZERO frontend
    changes. ``cmd_id`` is minted up front so the watcher can follow the
    command's stream while the blocking RPC wait runs.
    """
    import uuid as _uuid

    from lib.desktop import (
        format_desktop_result, get_command_stream, send_desktop_command)
    from lib.tasks_pkg.handlers.code_exec import _make_run_command_progress_cb

    command = fn_args.get('command', '')
    round_entry.setdefault('toolCallId', tc_id)
    round_entry.setdefault('toolName', 'run_command')

    def _finish(text, extra=None, badge=''):
        meta = {
            'toolName': 'run_command',
            'command': command,
            'output': (text or ''),
            'source': f'Remote:{remote["agent_id"][:8]}',
            'remoteRoot': remote['root'],
        }
        if badge:
            meta['badge'] = badge
        meta.update(extra or {})
        _finalize_tool_round(task, rn, round_entry, [meta])
        return tc_id, text, False

    from lib.project_mod.run_command import (
        parse_safe_directory_listing_command,
        parse_safe_file_find_command,
    )

    from lib.project_mod.tool_admission import Cancellation

    directory_listing = (
        parse_safe_directory_listing_command(command)
        if os.environ.get('TOFU_RUN_LS_FASTPATH', '1') != '0' else None)
    file_find = (
        parse_safe_file_find_command(command)
        if os.environ.get('TOFU_RUN_FIND_FASTPATH', '1') != '0' else None)
    plan = _rust_bridge.call(
        'handlers.plan_remote_run_command',
        {
            'fn_args': fn_args,
            'remote': remote,
            'directory_listing': directory_listing,
            'file_find': file_find,
        },
        sanitize=True,
    )

    def _finish_outcome(kind, text, result=None, badge=''):
        outcome = _rust_bridge.call(
            'handlers.format_remote_run_command_outcome',
            {
                'command': command,
                'remote': remote,
                'kind': kind,
                'text': str(text or ''),
                'result': result,
                'badge': str(badge or ''),
            },
            sanitize=True,
        )
        return _finish(
            str(outcome['text']), dict(outcome['meta']),
            badge=str((outcome['meta'] or {}).get('badge') or ''))

    if plan.get('action') == 'refuse_credentials':
        return _finish(str(plan.get('text') or ''), dict(plan.get('meta') or {}))

    if plan.get('ls_params'):
        params = dict(plan['ls_params'])
        logger.info(
            '[Remote] run_command routed plain ls → project_list_dir @%s:%s',
            remote['agent_id'][:8], remote['root'])
        result, error = send_desktop_command(
            'project_list_dir', params, timeout=None,
            target_agent_id=remote['agent_id'],
            user_id=task.get('_userId', '') or '',
            cancellation=Cancellation(task))
        if error:
            return _finish_outcome(
                'ls_error', _remote_error_text(task, remote, error))
        if isinstance(result, dict) and result.get('error'):
            logger.info(
                '[Remote] bounded ls declined operand; retaining shell: %s',
                result['error'])
        else:
            text = format_desktop_result(
                'project_list_dir', result if isinstance(result, dict) else {})
            return _finish_outcome('ls_ok', text)

    if plan.get('find_params'):
        params = dict(plan['find_params'])
        logger.info(
            '[Remote] run_command routed bounded find → project_find_files '
            '@%s:%s', remote['agent_id'][:8], remote['root'])
        result, error = send_desktop_command(
            'project_find_files', params, timeout=None,
            target_agent_id=remote['agent_id'],
            user_id=task.get('_userId', '') or '',
            cancellation=Cancellation(task))
        if error:
            return _finish_outcome(
                'find_error', _remote_error_text(task, remote, error))
        if isinstance(result, dict) and result.get('error'):
            logger.info(
                '[Remote] bounded find declined operand; retaining shell: %s',
                result['error'])
        else:
            text = (
                str(result.get('files') or '')
                if isinstance(result, dict) else format_desktop_result(
                    'project_find_files', result))
            return _finish_outcome('find_ok', text)

    cmd_id = _uuid.uuid4().hex
    # Worker execution owns an explicit timeout; bridge transport waits for its
    # observed outcome rather than inventing a second execution deadline.
    bridge_timeout = None

    progress_cb = _make_run_command_progress_cb(
        task, rn, round_entry, command, lifecycle=None)
    seen = {'stdout': 0, 'stderr': 0}
    stop = threading.Event()

    def _drain_once():
        stream = get_command_stream(cmd_id)
        if not stream:
            return False
        for name in ('stdout', 'stderr'):
            text = stream.get(name) or ''
            if len(text) > seen[name]:
                progress_cb(name, text[seen[name]:])
                seen[name] = len(text)
        return bool(stream.get('done'))

    def _watch():
        while not stop.is_set():
            if _drain_once():
                return
            stop.wait(0.25)  # 与 tool_progress 200ms 合并节奏同量级

    params = dict(plan.get('shell_params') or {})
    logger.info('[Remote] run_command streaming @%s:%s cmd=%s (task=%s)',
                remote['agent_id'][:8], remote['root'], cmd_id[:8],
                task_log_tag(task.get('id', '?')))
    watcher = threading.Thread(target=_watch, daemon=True)
    watcher.start()
    command_failed = True
    try:
        result, error = send_desktop_command(
            'project_run_command', params, timeout=bridge_timeout,
            target_agent_id=remote['agent_id'],
            user_id=task.get('_userId', '') or '', cmd_id=cmd_id,
            cancellation=Cancellation(task))
        command_failed = False
    finally:
        stop.set()
        watcher.join()
        try:
            _drain_once()
        except Exception:
            if not command_failed:
                raise
            logger.warning('Remote output drain failed after bridge failure', exc_info=True)
        finally:
            try:
                progress_cb.flush()
            except Exception:
                if not command_failed:
                    raise
                logger.warning('Remote output flush failed after bridge failure', exc_info=True)

    if error:
        return _finish_outcome(
            'shell_error', _remote_error_text(task, remote, error))
    result = result if isinstance(result, dict) else {}
    text = format_desktop_result('project_run_command', result)
    return _finish_outcome('shell_ok', text, result=result)


def _execute_remote_project_tool(task, fn_name, tc_id, fn_args, rn,
                                 round_entry, remote):
    """Route a project tool call to the bound agent's local root (RWA P3).

    服务器侧 FS 门(read-before-edit / freshness / abs_path_guard)刻意不
    适用 —— agent 对着自己声明的 share_roots 自守同款门(P1 约束⑤)。
    工具名不变(拍板 3A),串行写分区 + Manual 批准门原样继承。
    """
    from lib.desktop import format_desktop_result, send_desktop_command
    from lib.project_mod.tool_admission import Cancellation

    def _finish(text, badge=''):
        meta = build_project_tool_meta(fn_name, fn_args, text)
        meta['source'] = f'Remote:{remote["agent_id"][:8]}'
        meta['remoteRoot'] = remote['root']
        if badge:
            meta['badge'] = badge
        _record_producer_result_metadata(fn_name, text, round_entry)
        _finalize_tool_round(task, rn, round_entry, [meta])
        return tc_id, text, False

    if fn_name == 'run_command':
        return _execute_remote_run_command(
            task, tc_id, fn_args, rn, round_entry, remote)

    prepared = _rust_bridge.call(
        'handlers.prepare_remote_project_tool_call',
        {'fn_name': fn_name, 'fn_args': fn_args, 'remote': remote},
        sanitize=True,
    )
    if prepared.get('action') == 'refuse':
        return _finish(str(prepared.get('text') or ''),
                       badge=str(prepared.get('badge') or ''))
    if prepared.get('action') != 'dispatch':
        return _finish(
            f'Error: unsupported remote plan {prepared.get("action")!r}.',
            badge='remote unsupported')
    cmd_type = str(prepared['cmd_type'])
    params = dict(prepared['params'])
    bridge_timeout = None
    logger.info('[Remote] routing %s → %s @%s:%s (task=%s)', fn_name, cmd_type,
                remote['agent_id'][:8], remote['root'], task_log_tag(task.get('id', '?')))
    result, error = send_desktop_command(
        cmd_type, params, timeout=bridge_timeout,
        target_agent_id=remote['agent_id'],
        user_id=task.get('_userId', '') or '', cancellation=Cancellation(task))
    if error:
        return _finish(_remote_error_text(task, remote, error),
                       badge='remote error')
    if prepared.get('is_write'):
        from lib.project_mod.receipts import FileReceiptError, decode_write_receipts
        from lib.tasks_pkg.commit_round._derive import note_remote_file_changes
        try:
            entries = decode_write_receipts(
                result, list(prepared.get('receipt_paths') or ()))
            note_remote_file_changes(task.get('id'), task.get('_userId'), remote, entries)
        except FileReceiptError:
            logger.warning('[Remote] invalid committed-file receipts for task %s', task_log_tag(task.get('id', '')))
    return _finish(format_desktop_result(cmd_type, result))


def _execute_distributed_workspace_tool(
    task, fn_name, tc_id, fn_args, rn, round_entry, cfg, workspace_binding,
):
    """Route one project tool call over a Distributed Workspace via Rust `tofu-fabric`.

    Target resolution, placement context, path binding, SSH action planning and
    result formatting are Rust-owned; Python performs only the fabric inventory
    call, the two transport RPCs and local/remote execution glue.
    """
    from lib.desktop import fabric

    workspace_id = workspace_binding['workspace_id']
    owner = task.get('_userId')

    def _finish(text: str, location: dict | None = None, *, badge: str = '', status: str = 'done', extra: dict | None = None):
        meta = build_project_tool_meta(fn_name, fn_args, text)
        if location:
            meta['executionLocation'] = location
            meta['source'] = f"{location.get('nodeName', location.get('nodeId', ''))} · {location.get('accessKind', '')}"
        if badge:
            meta['badge'] = badge
        if extra:
            meta.update(extra)
        _finalize_tool_round(task, rn, round_entry, [meta], status=status)
        return tc_id, text, False

    try:
        built = fabric.project_owner_inventory(owner)
        inventory = built['inventory']
    except fabric.FabricError as exc:
        return _finish(f'Error: resource fabric unavailable ({exc})', badge='fabric error', status='error')

    target = _rust_bridge.call(
        'handlers.resolve_fabric_workspace_target',
        {
            'inventory': inventory,
            'workspace_id': workspace_id,
            'fn_name': fn_name,
            'fn_args': fn_args,
        },
        sanitize=True,
    )
    if not target.get('ok'):
        return _finish(
            str(target.get('text') or ''),
            badge=str(target.get('badge') or ''),
            status=str(target.get('status') or 'error'))
    logical = str(target['logical'])

    try:
        resolved = fabric.resolve_path(inventory, workspace_id, logical)
        decision = fabric.place(inventory, target['place_request'])
    except fabric.FabricError as exc:
        return _finish(f'Error: {exc}', badge='placement refused', status='error')

    context = _rust_bridge.call(
        'handlers.extract_fabric_placement_context',
        {
            'inventory': inventory,
            'workspace_id': workspace_id,
            'resolved': resolved,
            'decision': decision,
            'fn_name': fn_name,
            'fn_args': fn_args,
        },
        sanitize=True,
    )
    location = dict(context.get('location') or {})
    node_id = str(context.get('node_id') or '')
    node_name = str(context.get('node_name') or '')
    resource_id = str(context.get('resource_id') or '')
    access_kind = str(context.get('access_kind') or '')
    rel_inside = str(context.get('rel_inside') or '')

    if access_kind == 'local':
        from lib.project_mod import execute_tool
        text = execute_tool(
            fn_name, dict(context.get('tool_args') or {}),
            str(context.get('root_path') or ''),
            conv_id=task.get('convId'), task_id=task.get('id'), task=task,
        )
        return _finish(text, location)

    if access_kind == 'native':
        tc_out, text_out, flag = _execute_remote_project_tool(
            task, fn_name, tc_id, dict(context.get('tool_args') or {}),
            rn, round_entry,
            {'agent_id': node_id, 'root': str(context.get('root_name') or '')},
        )
        for item in round_entry.get('results') or []:
            if isinstance(item, dict):
                item['executionLocation'] = location
        return tc_out, text_out, flag

    # ── SSH / Agentless Node execution: plan in Rust, execute in tofu-fabric ──
    if access_kind == 'ssh':
        ssh_access = context.get('ssh_access')
        if not isinstance(ssh_access, dict):
            return _finish(f'Error: node {node_id} has no configured SSH access block', location, badge='ssh missing', status='error')
        version_cache = task.setdefault('_fabricFileVersions', {})
        version_key = (node_id, resource_id, rel_inside)
        plan = _rust_bridge.call(
            'handlers.plan_fabric_ssh_action',
            {
                'fn_name': fn_name,
                'fn_args': fn_args,
                'root_path': str(context.get('root_path') or ''),
                'node_id': node_id,
                'resource_id': resource_id,
                'filesystem_id': str(location.get('filesystemId') or ''),
                'rel_inside': rel_inside,
                'abs_target': str(context.get('abs_target') or ''),
                'expected_version': version_cache.get(version_key),
            },
            sanitize=True,
        )
        if not plan.get('supported'):
            return _finish(
                str(plan.get('text') or ''), location,
                badge=str(plan.get('badge') or ''),
                status=str(plan.get('status') or 'error'))
        try:
            reply = fabric.ssh_exec(ssh_access, **dict(plan['ssh_kwargs']))
        except fabric.FabricError as exc:
            retry_action = ''
            if exc.code == 'version_unknown':
                retry_action = fabric.retry_decision(
                    'write', {'state': 'unknown', 'detail': exc.message})['action']
            result = _rust_bridge.call(
                'handlers.format_fabric_ssh_result',
                {
                    'fn_name': fn_name,
                    'fn_args': fn_args,
                    'logical': logical,
                    'node_name': node_name,
                    'error_code': str(exc.code or ''),
                    'error_str': str(exc),
                    'error_message': str(getattr(exc, 'message', '') or ''),
                    'retry_action': str(retry_action or ''),
                },
                sanitize=True,
            )
            return _finish(
                str(result['text']), location,
                badge=str(result.get('badge') or ''),
                status=str(result.get('status') or 'error'),
                extra=result.get('extra'))
        result = _rust_bridge.call(
            'handlers.format_fabric_ssh_result',
            {
                'fn_name': fn_name,
                'fn_args': fn_args,
                'logical': logical,
                'node_name': node_name,
                'reply': reply,
            },
            sanitize=True,
        )
        cache_version = result.get('cache_version')
        if cache_version and fn_name in ('read_files', 'write_file'):
            version_cache[version_key] = cache_version
        return _finish(
            str(result['text']), location,
            badge=str(result.get('badge') or ''),
            status=str(result.get('status') or 'done'),
            extra=result.get('extra'))

    return _finish(f'Error: unsupported access kind {access_kind!r}', location, badge='unsupported', status='error')


def _admit_project_guidance(task, fn_name, fn_args):
    """Freeze a command's directory, then check scoped project guidance.

    Both steps are project admission and share its timing phase. Returns the
    admitted arguments and the guidance refusal text, if any.
    """
    from lib.tasks_pkg.project_guidance import check_project_guidance, freeze_project_command_cwd
    from lib.tools.execution_timing import timing_phase
    with timing_phase('project_admission'):
        if fn_name == 'run_command':
            fn_args = freeze_project_command_cwd(task, fn_args)
        return fn_args, check_project_guidance(task, fn_name, fn_args)


def _admit_project_execution(task, project_path, fn_name, fn_args):
    """Resolve the task-owned root and map explicit canonical tool paths."""
    from lib.tasks_pkg.workspace_delivery import (
        ensure_execution_roots, route_project_tool_args)
    from lib.tasks_pkg.workspace_binding import active_project_path
    ensure_execution_roots(task)
    return (active_project_path(task, project_path),
            route_project_tool_args(task, fn_name, fn_args))


def _execute_repo_map(task, fn_name, tc_id, fn_args, rn, round_entry, project_path,
                      repository_scanner):
    """repo_map: a read-only structural outline of the attached project root.

    Public scan/rank/render retains output policy. An explicitly composed
    native runtime supplies the owned scanner; omission uses the reference.
    """
    _rm_error = None
    _rm_stats: dict = {}
    try:
        if not project_path:
            raise ValueError('repo_map requires an attached project root')
        from lib.repo_map.api import generate_repo_map
        if repository_scanner is None and task.get('_repository_runtime') is not None:
            from lib.repo_map.native_runtime import scanner_for_task
            repository_scanner = scanner_for_task(task, project_path)
        _rm_text, _rm_stats = generate_repo_map(
            project_path,
            path=str(fn_args.get('path') or ''),
            focus=str(fn_args.get('focus') or ''),
            **({'scanner': repository_scanner} if repository_scanner is not None else {}),
        )
        tool_content = _rm_text
        ok = True
    except Exception as _e:
        logger.warning('[Tool:repo_map] failed: %s', _e, exc_info=True)
        _rm_error = f'Error: repo_map failed — {_e}'
        tool_content = _rm_error
        ok = False
    meta = build_project_tool_meta(fn_name, fn_args, tool_content)
    if ok and _rm_stats:
        meta['badge'] = (f'{_rm_stats["files_shown"]}/'
                         f'{_rm_stats["files_total"]} files')
        meta['stats'] = _rm_stats
    _finalize_tool_round(
        task, rn, round_entry, [meta],
        status='done' if ok else 'error')
    return tc_id, tool_content, False


def _plan_batch_edit_gate(
    gate: str, fn_name: str, fn_args: dict, skip_indices: list[int],
    flagged_paths: list[str], existing_batch_skips: dict,
    *, partition_failed: bool = False,
) -> dict[str, Any]:
    """One Rust decision for a batch read/freshness gate outcome."""
    return dict(_rust_bridge.call(
        'handlers.plan_batch_edit_gate_outcome',
        {
            'gate': str(gate),
            'fn_name': str(fn_name),
            'fn_args': fn_args,
            'skip_indices': list(skip_indices or ()),
            'flagged_paths': list(flagged_paths or ()),
            'existing_batch_skips': {
                str(index): str(reason)
                for index, reason in (existing_batch_skips or {}).items()
            },
            'partition_failed': bool(partition_failed),
        },
        sanitize=True,
    ))


def _finalize_batch_gate_refusal(
    task, fn_name, fn_args, tc_id, rn, round_entry, outcome: dict,
):
    """Settle a Rust-planned full gate refusal without executing any edit."""
    meta = build_project_tool_meta(fn_name, fn_args, str(outcome['text']))
    meta['badge'] = str(outcome.get('badge') or '')
    if outcome.get('refusal'):
        meta['refusal'] = dict(outcome['refusal'])
    _finalize_tool_round(
        task, rn, round_entry, [meta],
        status=str(outcome.get('status') or 'done'))
    return tc_id, str(outcome['text']), False


@tool_registry.tool('read_files', category='files',
                    description='Read one or more files (relative or absolute)')
@tool_registry.tool('inspect_image', category='files',
                    description='Zoom/rotate/crop view of a local image')
@tool_registry.tool('inspect_video', category='files',
                    description='Key frames, probe facts and transcript of a local video')
@tool_registry.tool_set(PROJECT_HANDLER_TOOL_NAMES, category='project',
                        description='Read/write/search project files',
                        content_args=('command',))
def _handle_project_tool(task, tc, fn_name, tc_id, fn_args, rn, round_entry, cfg, project_path, project_enabled, all_tools=None,
                         *, repository_scanner=None):

    file_source_capture = None
    if fn_name == 'read_files' and fn_args.get('bind_sources') is True:
        from lib.tasks_pkg.working_file_sources import FileReadCapture
        try:
            file_source_capture = FileReadCapture(task, tc_id)
        except (ValueError, PermissionError):
            pass  # Ordinary reads still work; the result declares missing coverage.

    from lib.project_dispatch.scope import tool_scope
    with tool_scope(task, fn_name, fn_args, project_path) as scope:
        if scope is not None:
            from lib.project_mod import execute_tool
            if remote_worktree_binding(cfg):
                raise ValueError('Scoped file tools cannot use a remote transport')
            tool_content = execute_tool(fn_name, fn_args, scope.root,
                conv_id=task.get('convId'), task_id=task['id'], task=task,
                file_source_capture=file_source_capture)
            meta = build_project_tool_meta(fn_name, fn_args, tool_content)
            _record_producer_result_metadata(fn_name, tool_content, round_entry)
            _finalize_tool_round(task, rn, round_entry, [meta],
                status='error' if meta.get('writeOk') is False else 'done')
            if file_source_capture is not None:
                try:
                    file_source_capture.publish(round_entry)
                except (TimeoutError, PermissionError):
                    pass  # Cancelled, expired or changed-scope reads publish no witness.
            return tc_id, tool_content, False

    from lib.tasks_pkg.workspace_delivery import execution_root_key
    from lib.tools.execution_timing import timing_phase
    with timing_phase('project_admission'):
        project_path, fn_args = _admit_project_execution(
            task, project_path, fn_name, fn_args)
    from lib.tasks_pkg.conversation_delivery import deferred_completion_refusal
    deferred_refusal = deferred_completion_refusal(task, fn_name, fn_args)
    if deferred_refusal:
        meta = build_project_tool_meta(fn_name, fn_args, deferred_refusal)
        meta.update(notRun=True, exitCode='not-run', badge='unsupported')
        _finalize_tool_round(task, rn, round_entry, [meta], status='error')
        return tc_id, deferred_refusal, False

    _result_projection_items = [] if fn_name == 'read_files' else None
    _distributed = distributed_workspace_binding(cfg)
    if _distributed:
        return _execute_distributed_workspace_tool(
            task, fn_name, tc_id, fn_args, rn, round_entry, cfg, _distributed)

    _remote = remote_worktree_binding(cfg)
    if _remote:
        preflight = _rust_bridge.call(
            'handlers.evaluate_project_remote_preflight',
            {'fn_name': fn_name, 'fn_args': fn_args},
            sanitize=True,
        )
        if preflight.get('refused'):
            tool_content = str(preflight.get('text') or '')
            meta = build_project_tool_meta(fn_name, fn_args, tool_content)
            meta.update(preflight.get('meta_update') or {})
            _finalize_tool_round(
                task, rn, round_entry, [meta],
                status=str(preflight.get('status') or 'error'))
            return tc_id, tool_content, False
        return _execute_remote_project_tool(
            task, fn_name, tc_id, fn_args, rn, round_entry, _remote)


    fn_args, guidance_refusal = _admit_project_guidance(task, fn_name, fn_args)
    if guidance_refusal:
        meta = build_project_tool_meta(fn_name, fn_args, guidance_refusal)
        meta.update(notRun=True, badge='review project guidance')
        _finalize_tool_round(task, rn, round_entry, [meta], status='error')
        return tc_id, guidance_refusal, False

    from lib.tasks_pkg.workspace_delivery import rebind_project_tool_arguments
    with timing_phase('project_admission'):
        fn_args = rebind_project_tool_arguments(task, fn_args)
    if fn_name == 'run_command':
        from lib.tasks_pkg.workspace_delivery import prepare_worker_command_runtime
        prepare_worker_command_runtime(task, fn_args.get('command') or '')

    if fn_name == 'run_command':
        from lib.tasks_pkg.handlers.authenticated_download import (
            maybe_redirect_authenticated_download,
        )
        redirected = maybe_redirect_authenticated_download(
            task=task,
            cfg=cfg,
            command=str((fn_args or {}).get('command') or ''),
        )
        if redirected is not None:
            safe_args = dict(fn_args or {})
            safe_args['command'] = redirected.display_command
            round_entry['authenticatedDownloadRedirected'] = True
            meta = build_project_tool_meta(
                fn_name, safe_args, redirected.tool_content)
            meta['badge'] = redirected.badge
            meta['authenticatedDownloadRedirected'] = True
            if redirected.receipt:
                meta['serverStagingReceipt'] = redirected.receipt
            _finalize_tool_round(
                task, rn, round_entry, [meta],
                status='done' if redirected.ok else 'error')
            return tc_id, redirected.tool_content, False

    # ── repo_map: structural outline, read-only ──
    if fn_name == 'repo_map':
        return _execute_repo_map(task, fn_name, tc_id, fn_args, rn, round_entry,
                                 project_path, repository_scanner)
    _gate_skip_note = None
    _batch_skips = {}
    _skip_idx: list[int] = []
    _stale_idx: list[int] = []
    _unread_raw: list[str] = []
    _stale_raw: list[str] = []
    _execution_args = fn_args
    _atomic_batch = ((fn_name == 'edit_file' and fn_args.get('atomic') is not False)
                     or (fn_name == 'apply_diffs' and fn_args.get('atomic') is True))
    _filtered_edits: list | None = None
    if fn_name in ('apply_diff', 'insert_content') and project_path:
        try:
            _gate_err = check_read_before_edit(task, fn_name, fn_args, project_path)
        except Exception as _ge:
            logger.warning('[ReadGate] check failed for %s (allowing through): %s',
                           fn_name, _ge, exc_info=True)
            _gate_err = None
        if _gate_err:
            meta = build_project_tool_meta(fn_name, fn_args, _gate_err)
            meta['badge'] = 'read first'
            meta['refusal'] = {'kind': 'read_first',
                               'paths': _collect_target_paths(fn_name, fn_args)}
            _finalize_tool_round(task, rn, round_entry, [meta])
            return tc_id, _gate_err, False
    elif fn_name in ('edit_file', 'apply_diffs', 'insert_contents') and project_path:
        _partition_failed = False
        try:
            _skip_idx, _unread_raw = partition_batch_edits(task, fn_name, fn_args, project_path)
        except Exception as _ge:
            logger.warning('[ReadGate] partition failed for %s (atomic=%s): %s',
                           fn_name, _atomic_batch, _ge, exc_info=True)
            _partition_failed = True
            _skip_idx, _unread_raw = [], []
        _read_outcome = _plan_batch_edit_gate(
            'read_first', fn_name, fn_args, _skip_idx, _unread_raw,
            _batch_skips, partition_failed=_partition_failed)
        _read_action = str(_read_outcome.get('action') or 'allow')
        if _read_action in ('refuse_unavailable', 'refuse'):
            if _read_action == 'refuse':
                logger.info('[ReadGate] Refused all %d edit(s) of %s for unread file(s) %s (task=%s)',
                            int(_read_outcome.get('edits_count') or 0), fn_name,
                            ', '.join(_unread_raw), task_log_tag(task.get('id', '?')))
            return _finalize_batch_gate_refusal(
                task, fn_name, fn_args, tc_id, rn, round_entry, _read_outcome)
        if _read_action == 'partial':
            _batch_skips = {
                int(index): str(reason)
                for index, reason in (_read_outcome.get('batch_skips') or {}).items()
            }
            _gate_skip_note = str(_read_outcome.get('skip_note') or '')
            _filtered_edits = list(_read_outcome.get('filtered_edits') or ())
            logger.info('[ReadGate] Partial %s: skipped %d/%d edit(s) for unread file(s) %s (task=%s)',
                        fn_name, int(_read_outcome.get('skipped_count') or 0),
                        int(_read_outcome.get('edits_count') or 0),
                        ', '.join(_unread_raw), task_log_tag(task.get('id', '?')))

    _fresh_skip_note = None
    if fn_name in ('write_file', 'apply_diff', 'insert_content') and project_path:
        try:
            _fresh_err = check_write_freshness(task, fn_name, fn_args, project_path)
        except Exception as _fe:
            logger.warning('[FreshGate] check failed for %s (allowing through): %s',
                           fn_name, _fe, exc_info=True)
            _fresh_err = None
        if _fresh_err:
            meta = build_project_tool_meta(fn_name, fn_args, _fresh_err)
            meta['badge'] = 'stale'
            meta['refusal'] = {'kind': 'stale',
                               'paths': _collect_target_paths(fn_name, fn_args)}
            _finalize_tool_round(task, rn, round_entry, [meta])
            return tc_id, _fresh_err, False
    elif fn_name in ('edit_file', 'apply_diffs', 'insert_contents') and project_path:
        _partition_failed = False
        try:
            _stale_idx, _stale_raw = partition_stale_edits(task, fn_args, project_path)
        except Exception as _fe:
            logger.warning('[FreshGate] partition failed for %s (atomic=%s): %s',
                           fn_name, _atomic_batch, _fe, exc_info=True)
            _partition_failed = True
            _stale_idx, _stale_raw = [], []
        _fresh_outcome = _plan_batch_edit_gate(
            'stale', fn_name, fn_args, _stale_idx, _stale_raw,
            _batch_skips, partition_failed=_partition_failed)
        _fresh_action = str(_fresh_outcome.get('action') or 'allow')
        if _fresh_action in ('refuse_unavailable', 'refuse'):
            if _fresh_action == 'refuse':
                logger.info('[FreshGate] Refused all %d edit(s) of %s for stale file(s) %s (task=%s)',
                            int(_fresh_outcome.get('edits_count') or 0), fn_name,
                            ', '.join(_stale_raw), task_log_tag(task.get('id', '?')))
            return _finalize_batch_gate_refusal(
                task, fn_name, fn_args, tc_id, rn, round_entry, _fresh_outcome)
        if _fresh_action == 'partial':
            _batch_skips = {
                int(index): str(reason)
                for index, reason in (_fresh_outcome.get('batch_skips') or {}).items()
            }
            _fresh_skip_note = str(_fresh_outcome.get('skip_note') or '')
            _filtered_edits = list(_fresh_outcome.get('filtered_edits') or ())
            logger.info('[FreshGate] Partial %s: skipped %d/%d stale-target edit(s) %s (task=%s)',
                        fn_name, int(_fresh_outcome.get('skipped_count') or 0),
                        int(_fresh_outcome.get('edits_count') or 0),
                        ', '.join(_stale_raw), task_log_tag(task.get('id', '?')))

    _admitted_indices = []
    if _batch_skips:
        import copy
        _execution_args = copy.deepcopy(fn_args)
        _admitted_indices = [i for i in range(len(fn_args['edits'])) if i not in _batch_skips]
        if _filtered_edits is not None:
            _execution_args['edits'] = _filtered_edits
        else:
            _execution_args['edits'] = [_execution_args['edits'][i] for i in _admitted_indices]
    _read_observations = []

    from lib.project_mod.abs_path_guard import (
        reset_restricted, set_restricted, task_is_remote,
    )
    _abs_token = set_restricted(task_is_remote(task))
    _root_conv_id = execution_root_key(task)
    try:
        from lib.tasks_pkg.handlers._project_execution import execute_local_project_tool
        execution = execute_local_project_tool(
            task, cfg, fn_name, tc_id, fn_args, rn, round_entry, project_path,
            root_conv_id=_root_conv_id, execution_args=_execution_args,
            result_projection_items=_result_projection_items,
            file_source_capture=file_source_capture,
            read_observations=_read_observations)
        tool_content = execution.content
        _recorded_file_changes = execution.recorded_file_changes
        if execution.background_command_id is not None:
            meta = build_project_tool_meta(fn_name, fn_args, tool_content)
            meta.pop('notRun', None)
            meta.pop('reason', None)
            meta.update(exitCode='background', backgrounded=True,
                        backgroundCommandId=execution.background_command_id, badge='background',
                        timedOut=False)
            _finalize_tool_round(task, rn, round_entry, [meta])
            return tc_id, tool_content, False
    finally:
        reset_restricted(_abs_token)


    if _batch_skips:
        from lib.tasks_pkg.handlers._read_gate import restore_batch_result_indexes
        tool_content = restore_batch_result_indexes(
            tool_content, fn_args['edits'], _admitted_indices, _batch_skips)
    _svg_renders = []
    if fn_name == 'read_files':
        try:
            from lib.project_mod.read_tools import drain_svg_render_signals
            _svg_renders = drain_svg_render_signals()
        except Exception as e:
            logger.debug('[Project] drain_svg_render_signals failed (non-fatal): %s', e)

    if fn_name in ('read_files', 'inspect_image'):
        try:
            record_read_paths(task, fn_args, project_path, tool_content,
                              observations=_read_observations, round_entry=round_entry)

            # Host-owned per-item evidence for the read-first history scan.
            # Raw tool output cannot distinguish file contents from headers.
            round_entry['_readObservedPaths'] = [item.abs_path for item in _read_observations]
        except Exception as _fe:
            logger.debug('[FreshGate] read-token record failed (non-fatal): %s', _fe)

    from lib.tools.rich_response import image_posthook
    _response_assets = image_posthook(task, fn_name, fn_args, project_path, tool_content)

    from lib.tasks_pkg.handlers._project_presentation import prepare_project_image_result
    image_result = prepare_project_image_result(
        fn_name, fn_args, tool_content,
        svg_renders=_svg_renders, response_assets=_response_assets)
    if image_result is not None:
        tool_content, meta = image_result
        _finalize_tool_round(task, rn, round_entry, [meta])
        return tc_id, tool_content, False

    try:
        meta = build_project_tool_meta(fn_name, fn_args, tool_content)
    except Exception as e:
        logger.warning('[Executor] build_project_tool_meta failed for %s: %s', fn_name, e, exc_info=True)
        meta = _build_simple_meta(
            fn_name, tool_content, source='Project',
            snippet=f'{fn_name} (meta build error)',
            extra={'url': ''},
        )

    is_bg_result = False
    if fn_name == 'run_command':
        from lib.tasks_pkg.handlers._background_command import is_background_command_result
        is_bg_result = is_background_command_result(tool_content)
    post = _rust_bridge.call(
        'handlers.project_tool_postprocess_meta',
        {
            'fn_name': fn_name,
            'meta': meta,
            'is_background_result': is_bg_result,
            'command': str(fn_args.get('command') or ''),
            'response_assets': _response_assets,
            'tool_content_is_str': isinstance(tool_content, str),
            'background_command_id': str(round_entry.get('backgroundCommandId') or ''),
            'grep_search_intercepted': bool(round_entry.get('grepSearchIntercepted')),
            'journal_root': os.path.abspath(project_path) if (fn_name == 'run_command' and project_path) else '',
            'recorded_file_changes': _recorded_file_changes if fn_name == 'run_command' else [],
            'has_gate_skip': bool(_gate_skip_note),
            'unread_paths': list(_unread_raw) if _gate_skip_note else [],
            'gate_skipped': len(_skip_idx) if _gate_skip_note else 0,
            'has_fresh_skip': bool(_fresh_skip_note),
            'stale_paths': list(_stale_raw) if _fresh_skip_note else [],
            'fresh_skipped': len(_stale_idx) if _fresh_skip_note else 0,
            'proceeded': len(_admitted_indices),
            'svg_renders': _svg_renders,
        },
        sanitize=True,
    )
    meta = dict(post['meta'])
    if post.get('append_text') and isinstance(tool_content, str):
        tool_content += post['append_text']

    if fn_name == 'run_command':
        from lib.tasks_pkg.workspace_delivery import record_worker_verification
        try:
            record_worker_verification(task, fn_args, project_path, meta)
        except Exception as error:
            logger.warning('Workspace verifier receipt pending task=%s: %s', task['id'], error)

    if fn_name in ('write_file', 'edit_file', 'apply_diff', 'apply_diffs', 'insert_content', 'insert_contents') and project_path:
        try:
            from lib.tasks_pkg.handlers._project_presentation import maybe_promote_write_to_artifact
            maybe_promote_write_to_artifact(task, fn_name, fn_args, project_path, meta)
        except Exception as e:
            logger.debug('[Artifacts] promotion path failed (non-fatal): %s', e, exc_info=True)

    try:
        from lib.project_mod.write_tools import drain_root_added_signals
        _new_roots = drain_root_added_signals()
        if _new_roots:
            from lib.agent_core.events import EventType, emit
            emit(task, EventType.WORKSPACE_ROOT_ADDED, roots=_new_roots)
            logger.info('[Project] workspace_root_added emitted for %d new root(s): %s',
                        len(_new_roots), ', '.join(r.get('rootName', '?') for r in _new_roots))
    except Exception as e:
        logger.debug('[Project] workspace_root_added emit failed (non-fatal): %s', e)

    if project_path and (fn_name in (
            'write_file', 'edit_file', 'apply_diff', 'apply_diffs',
            'insert_content', 'insert_contents')
            or (fn_name == 'run_command' and meta.get('fileChanges'))):
        try:
            from lib.conversations.project_brain import schedule_file_signal
            schedule_file_signal(
                task,
                project_path,
                fn_name=fn_name,
                fn_args=fn_args,
                tool_content=tool_content,
                meta=meta,
            )
        except Exception as e:
            logger.debug('[ProjectBrain] file signal skipped: %s', e)

    if _fresh_skip_note and isinstance(tool_content, str):
        tool_content = f'{_fresh_skip_note}\n\n{tool_content}'
    if _gate_skip_note and isinstance(tool_content, str):
        tool_content = f'{_gate_skip_note}\n\n{tool_content}'

    if fn_name == 'write_file' and meta.get('writeOk') is False:
        from lib.tasks_pkg.executor._effects import effect_inspection_action
        inspection_action = effect_inspection_action(round_entry.get('executionEffect'))
        if inspection_action:
            tool_content = f'{tool_content}\n\n{inspection_action}'

    _record_producer_result_metadata(fn_name, tool_content, round_entry)
    _finalize_tool_round(
        task, rn, round_entry, [meta],
        status='error' if meta.get('writeOk') is False else 'done')
    if file_source_capture is not None:
        try:
            file_source_capture.publish(round_entry)
        except (TimeoutError, PermissionError):
            pass  # No witness crosses a cancellation/scope fence.
    if (fn_name == 'read_files' and isinstance(tool_content, str)
            and _result_projection_items and isinstance(round_entry, dict)):
        round_entry[TOOL_RESULT_PROJECTION_ITEMS_KEY] = \
            _result_projection_items
    return tc_id, tool_content, False


def _register_live_file_change_stamping() -> None:
    """Subscribe the commit-round live stamp to journal records.

    ``handlers/__init__`` imports this module at gateway build — before any
    tool can execute — so the listener is in place ahead of the first
    task-stamped journal write.  Lazy imports keep project_mod/commit_round
    out of this HOT_PATH module's import graph.
    """
    try:
        from lib.project_mod.modifications import register_live_change_listener
        from lib.tasks_pkg.commit_round._derive import note_live_file_change
        register_live_change_listener(note_live_file_change)
    except Exception as e:
        logger.warning('[Project] live file-change stamping unavailable: %s', e)


_register_live_file_change_stamping()
