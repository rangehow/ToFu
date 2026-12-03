"""Signal-driven Project Brain application boundary backed by Rust domain ops."""
from __future__ import annotations

import hashlib
import os
import signal
import subprocess
import threading
import time
import uuid
from collections import deque
from collections.abc import Mapping
from contextvars import copy_context
from pathlib import Path
from typing import Any

from lib.conversations import _rust_bridge as _rb
from lib.log import get_logger
from lib.runtime.work_process_priority import work_process_argv
from lib.tools.process_environment import inherited_child_environment
from .project_identity import normalize_project_path, project_channel_key

logger = get_logger(__name__)
WORK_TRIGGER_TODO, WORK_TRIGGER_FILE, WORK_TRIGGER_ISOLATED = 'todo_write', 'file_write', 'isolated_workspace'
WORK_TERMINAL_STATUSES = frozenset({'completed', 'failed', 'cancelled', 'interrupted'})
_TITLE_PATH, _TITLE_REQUEST, _TITLE_GOAL, _TITLE_TODO_UNFINISHED, _TITLE_TODO_ACTIVE = 100, 200, 300, 400, 500
_WRITE_TOOLS = frozenset({'write_file', 'edit_file', 'apply_diff', 'apply_diffs', 'insert_content', 'insert_contents'})
_MAX_CHECKER_OUTPUT_CHARS = 4000
_MAX_CHECKER_OUTPUT_BYTES = _MAX_CHECKER_OUTPUT_CHARS * 4
_MAX_NARRATIVE_BYTES = 720
_OLD_ENGINE_STATUS_REFUSAL = 'Invalid Project work terminal status'
_WORK_RESULT_VERBS = {'completed': '完成了', 'failed': '未能完成', 'cancelled': '已取消', 'interrupted': '已中断·重启后继续'}
_NARRATIVE_KIND_LABELS = {'decision': '项目决策', 'note': '备注'}
_work_signal_lock = threading.Lock()
_signal_lanes_lock = threading.Lock()
_signal_lanes: dict[int, '_SignalLane'] = {}
_signal_executor = None


def get_storage_client(*, write: bool = False):
    from lib.storage import get_storage_client as storage_client
    return storage_client(write=write)


def _owner(task: dict) -> int:
    from lib.tasks_pkg.manager import task_user_id
    return int(task_user_id(task))


def _command(operation: str, project_path: str, *, user_id: int, command_id: str, **payload: Any) -> dict:
    project_key = normalize_project_path(project_path)
    result = get_storage_client(write=True).command(
        operation, {'owner_user_id': int(user_id), 'project_key': project_key, **payload}, command_id)
    hint = (result or {}).get('pushHint') if isinstance(result, dict) else None
    if hint:
        _push_project_hint(project_key, int(user_id), dict(hint))
    return result or {}


def _push_project_hint(project_key: str, user_id: int, hint: dict) -> None:
    try:
        from lib.agent_core.push import push_event
        push_event('project', project_channel_key(project_key), hint, user_id=int(user_id))
    except Exception as exc:
        logger.debug('[ProjectBrain] push hint skipped: %s', exc)


def read_projection(project_path: str, *, user_id: int) -> dict:
    project_key = normalize_project_path(project_path)
    if not project_key:
        return {'version': 1, 'projectKey': '', 'headSequence': 0, 'checkpointSequence': 0,
                'workItems': [], 'narratives': [], 'charter': {'decisions': []}, 'checkers': [], 'watch': []}
    return get_storage_client().query('project_brain.get', {'owner_user_id': int(user_id), 'project_key': project_key})


def board_projection(project_path: str, *, user_id: int) -> dict:
    return _rb.invoke('project_domain', 'project_board_projection', projection=read_projection(project_path, user_id=user_id))


def feed_projection(project_path: str, *, user_id: int, since_sequence: int = 0, limit: int = 100) -> dict:
    return _rb.invoke('project_domain', 'project_feed_projection',
        projection=read_projection(project_path, user_id=user_id),
        since_sequence=int(since_sequence or 0), limit=int(limit or 100))


def status_projection(project_path: str, *, user_id: int) -> dict:
    return _rb.invoke('project_domain', 'project_status_projection', projection=read_projection(project_path, user_id=user_id))


def charter_projection(project_path: str, *, user_id: int) -> dict:
    p = read_projection(project_path, user_id=user_id)
    return {'project': p.get('projectKey') or '', 'decisions': list((p.get('charter') or {}).get('decisions') or ())}


def checker_catalog(project_path: str, *, user_id: int) -> dict:
    return _rb.invoke('project_domain', 'project_checker_catalog', projection=read_projection(project_path, user_id=user_id))


def watch_projection(project_path: str, *, user_id: int) -> dict:
    p = read_projection(project_path, user_id=user_id)
    return {'project': p.get('projectKey') or '', 'items': list(p.get('watch') or ())}


def deterministic_work_id(task_id: str) -> str:
    return _rb.invoke('project_domain', 'deterministic_work_id', task_id=str(task_id))


def _first_line(value: Any, limit: int = 500) -> str:
    return _rb.invoke('text', 'first_line', text=str(value or ''), limit=int(limit))


def _bounded_utf8(value: Any, max_bytes: int) -> str:
    return _rb.invoke('text', 'bounded_utf8', text=str(value or ''), max_bytes=int(max_bytes))


def _title_candidate(task: dict, *, todos: list[dict] | None = None, first_path: str = '') -> tuple[str, int]:
    cfg = task.get('config') if isinstance(task.get('config'), dict) else {}
    goal = task.get('_goal') if isinstance(task.get('_goal'), dict) else {}
    res = _rb.invoke('project_domain', 'title_candidate',
        task={'_todos': [i for i in (task.get('_todos') or ()) if isinstance(i, dict)],
              'goalTitle': task.get('goalTitle'), 'config': {'goalTitle': cfg.get('goalTitle')},
              '_goal': {'title': goal.get('title')}, 'lastUserQuery': task.get('lastUserQuery')},
        todos=[i for i in todos if isinstance(i, dict)] if todos else None, first_path=str(first_path or ''))
    return res['title'], res['priority']


def ensure_work_item(task: dict, project_path: str, *, trigger: str, todos: list[dict] | None = None, first_path: str = '') -> str:
    if not project_path or task.get('_transientRuntime'):
        return ''
    task_id, conv_id = str(task.get('id') or '').strip(), str(task.get('convId') or '').strip()
    if not (task_id and conv_id):
        return ''
    from lib.tasks_pkg.workspace_delivery import canonical_work_path
    project_path = canonical_work_path(task, project_path)
    work_id = deterministic_work_id(task_id)
    title, priority = _title_candidate(task, todos=todos, first_path=first_path)
    if not task.get('_projectWorkId'):
        with _work_signal_lock:
            if not task.get('_projectWorkId'):
                now_ms = int(time.time() * 1000)
                item = _rb.invoke('domain_batch2_ops', 'build_work_item_start',
                    work_id=work_id, task_id=task_id, conversation_id=conv_id,
                    title=title, trigger=trigger, now_ms=now_ms, priority=priority)
                _command('project_brain.work.start', project_path, user_id=_owner(task),
                         command_id=f'project-work-start:{work_id}', work_item=item, timestamp=now_ms)
                task['_projectWorkId'], task['_projectWorkTitlePriority'] = work_id, priority
                task['_projectWorkPath'] = normalize_project_path(project_path)
    if task.get('_projectWorkId') and priority > int(task.get('_projectWorkTitlePriority') or 0) and not task.get('_projectWorkTitleRefined'):
        res = _command('project_brain.work.refine', project_path, user_id=_owner(task),
                       command_id=f'project-work-refine:{work_id}', work_id=work_id, title=title, title_priority=priority)
        if (res.get('event') or {}).get('kind') == 'work_title_refined':
            task['_projectWorkTitlePriority'], task['_projectWorkTitleRefined'] = priority, True
    return work_id


def note_todo_signal(task: dict, project_path: str, todos: list[dict], *, accepted: bool) -> str:
    return ensure_work_item(task, project_path, trigger=WORK_TRIGGER_TODO, todos=todos) if accepted else ''


def note_isolated_workspace_signal(task: dict, project_path: str) -> str:
    if not project_path or task.get('_transientRuntime') or not str(task.get('id') or '').strip():
        return ''
    from lib.tasks_pkg.workspace_delivery import admitted_checkout_root, canonical_work_path
    if (task.get('_workspaceDelivery') or {}).get('repositories'):
        return ensure_work_item(task, canonical_work_path(task, project_path), trigger=WORK_TRIGGER_ISOLATED)
    checkout_root = admitted_checkout_root(task, project_path)
    if checkout_root == '':
        return ''
    from lib.integration_control import has_active_workspace_for_work
    if not has_active_workspace_for_work(project_path, deterministic_work_id(str(task.get('id') or '').strip()),
                                         user_id=_owner(task), checkout_root=checkout_root or ''):
        return ''
    return ensure_work_item(task, project_path, trigger=WORK_TRIGGER_ISOLATED)


def _normalize_changed_path(project_path: str, path: str) -> str:
    raw = str(path or '').strip()
    if not raw:
        return ''
    project, candidate = Path(normalize_project_path(project_path)), Path(os.path.expanduser(raw))
    if candidate.is_absolute():
        try:
            raw = str(candidate.resolve().relative_to(project.resolve()))
        except (OSError, ValueError):
            raw = str(candidate.resolve())
    return raw.replace('\\', '/').strip('/')[:4096]


def changed_paths_from_tool(fn_name: str, fn_args: dict, meta: dict | None, project_path: str) -> list[str]:
    raw_paths = _rb.invoke('domain_batch2_ops', 'extract_changed_paths_raw',
        fn_name=fn_name, write_tools=list(_WRITE_TOOLS),
        fn_args=fn_args if isinstance(fn_args, dict) else {}, meta=meta if isinstance(meta, dict) else None)
    return list(dict.fromkeys(p for p in (_normalize_changed_path(project_path, r) for r in raw_paths) if p))


def _tool_succeeded(tool_content: Any) -> bool:
    return bool(_rb.invoke('project_domain', 'tool_succeeded',
        tool_content=tool_content if isinstance(tool_content, dict) else str(tool_content or '')))


def note_file_signal(task: dict, project_path: str, *, fn_name: str, fn_args: dict, tool_content: Any, meta: dict | None = None) -> str:
    paths = changed_paths_from_tool(fn_name, fn_args, meta, project_path)
    return _apply_file_signal(task, project_path, paths, meta) if paths and _tool_succeeded(tool_content) else ''


def _apply_file_signal(task: dict, project_path: str, paths: list[str], meta: dict | None) -> str:
    from lib.tools.execution_timing import timing_phase
    with timing_phase('integration_radar'):
        _note_integration_radar(task, project_path, paths)
    with timing_phase('project_work_record'):
        return _record_work_change(task, project_path, paths, meta)


class _SignalLane:
    __slots__ = ('jobs', 'drained')

    def __init__(self) -> None:
        self.jobs: deque = deque()
        self.drained = threading.Event()


def schedule_file_signal(task: dict, project_path: str, *, fn_name: str, fn_args: dict, tool_content: Any, meta: dict | None = None) -> None:
    paths = changed_paths_from_tool(fn_name, fn_args, meta, project_path)
    if not paths or not _tool_succeeded(tool_content):
        return
    context, snapshot = copy_context(), (dict(meta) if isinstance(meta, dict) else None)
    job = lambda: context.run(_apply_file_signal, task, project_path, paths, snapshot)
    key = id(task)
    with _signal_lanes_lock:
        lane = _signal_lanes.get(key)
        start = lane is None
        if start:
            lane = _signal_lanes[key] = _SignalLane()
        lane.jobs.append(job)
    if start:
        try:
            _file_signal_executor().submit(_drain_signal_lane, key, lane)
        except RuntimeError:
            _drain_signal_lane(key, lane)


def _file_signal_executor():
    global _signal_executor
    with _signal_lanes_lock:
        if _signal_executor is None:
            from lib.observability import InstrumentedThreadPoolExecutor
            _signal_executor = InstrumentedThreadPoolExecutor(
                max_workers=1, metric_pool='write-signal', thread_name_prefix='write-signal')
        return _signal_executor


def _drain_signal_lane(key: int, lane: _SignalLane) -> None:
    finished = False
    try:
        while True:
            with _signal_lanes_lock:
                if not lane.jobs:
                    del _signal_lanes[key]
                    lane.drained.set()
                    finished = True
                    return
                job = lane.jobs.popleft()
            try:
                job()
            except Exception as exc:
                logger.debug('[ProjectBrain] file signal skipped: %s', exc)
    finally:
        if not finished:
            with _signal_lanes_lock:
                if _signal_lanes.get(key) is lane:
                    del _signal_lanes[key]
                lane.drained.set()


def flush_file_signals(task: dict) -> None:
    with _signal_lanes_lock:
        lane = _signal_lanes.get(id(task))
    if lane is not None:
        lane.drained.wait()


def _record_work_change(task: dict, project_path: str, paths: list[str], meta: dict | None) -> str:
    work_id = ensure_work_item(task, project_path, trigger=WORK_TRIGGER_FILE, first_path=paths[0])
    if not work_id:
        return ''
    project_path = task.get('_projectWorkPath') or project_path
    artifacts = ([{'id': str(meta.get('artifactId') or ''), 'title': str(meta.get('artifactTitle') or ''),
                   'format': str(meta.get('artifactFormat') or ''), 'path': paths[0]}]
                 if isinstance(meta, dict) and meta.get('artifactId') else [])
    digest = hashlib.sha256('\0'.join([work_id, *paths, repr(artifacts)]).encode('utf-8')).hexdigest()[:24]
    command_id = f'project-work-change:{work_id}:{digest}'
    acked = task.setdefault('_projectWorkChangeCommands', [])
    if command_id not in acked:
        _command('project_brain.work.change', project_path, user_id=_owner(task), command_id=command_id,
                 work_id=work_id, changed_paths=paths, artifacts=artifacts)
        acked.append(command_id)
    task['_projectChangedPaths'] = list(dict.fromkeys([*(task.get('_projectChangedPaths') or ()), *paths]))
    return work_id


def _queue_radar_advice(task: dict, project_path: str, advice: list[tuple[str, str]], path: str) -> None:
    if not advice:
        return
    from lib.project_mod.integration_radar import queue_transient_advisories
    if any(queue_transient_advisories(task, advice)) and project_path:
        _push_project_hint(normalize_project_path(project_path), _owner(task),
                           {'type': 'path_overlap', 'path': path, 'taskIds': [str(task.get('id') or '')]})


def _note_integration_radar(task: dict, bound_root: str, changed_paths: list[str]) -> None:
    if task.get('_transientRuntime'):
        return
    try:
        from lib.project_mod.integration_radar import note_writes
        advice = note_writes(task, bound_root, changed_paths)
    except Exception as exc:
        logger.debug('[ProjectBrain] integration radar failed soft: %s', exc)
        return
    _queue_radar_advice(task, task.get('_projectWorkPath') or bound_root, advice, changed_paths[0])


def queue_radar_notices(task: dict) -> None:
    from lib.project_mod.integration_radar import queue_radar_notices as queue
    before = len(task.get('_projectOverlapAdvisories') or ())
    queue(task)
    project_path = str((task.get('config') or {}).get('projectPath') or '')
    if project_path and len(task.get('_projectOverlapAdvisories') or ()) > before:
        _push_project_hint(normalize_project_path(project_path), _owner(task),
                           {'type': 'path_overlap', 'path': '', 'taskIds': [str(task.get('id') or '')]})


def _compose_work_result_summary(task: dict, *, result_summary: str = '') -> str:
    try:
        from lib.tools.todo import todo_state_from_task
        todos = [i for i in (todo_state_from_task(task).get('todos') or ()) if isinstance(i, dict)]
    except Exception as _e:
        logger.debug('compose work result summary failed: %s', _e)
        todos = []
    return _rb.invoke('project_domain', 'compose_work_result_summary',
        result_summary=str(result_summary or ''), error_text=str(task.get('error') or ''),
        content_text=str(task.get('content') or ''), todos=todos)


def settle_work_item(task: dict, project_path: str, *, result_summary: str = '') -> str:
    from lib.tasks_pkg.workspace_delivery import settle_task_workspaces, work_result_summary, workspace_outcome
    settle_task_workspaces(task, project_path)
    work_id = str(task.get('_projectWorkId') or '')
    if not work_id:
        return ''
    project_path = task.get('_projectWorkPath') or project_path
    status = workspace_outcome(dict(task, status=task.get('status') or 'done'))
    summary = _rb.invoke('domain_batch2_ops', 'compose_settled_work_summary',
        summary=_compose_work_result_summary(task, result_summary=result_summary),
        delivery_summary=work_result_summary(task) or '', max_bytes=_MAX_NARRATIVE_BYTES)
    try:
        _command('project_brain.work.finish', project_path, user_id=_owner(task),
                 command_id=f'project-work-finish:{work_id}', work_id=work_id, status=status, result_summary=summary)
    except Exception as exc:
        if status != 'interrupted' or _OLD_ENGINE_STATUS_REFUSAL not in str(exc):
            raise
        status = 'cancelled'
        _command('project_brain.work.finish', project_path, user_id=_owner(task),
                 command_id=f'project-work-finish:{work_id}:pre-interrupted-store',
                 work_id=work_id, status=status, result_summary=summary)
    task.pop('_projectOverlapAdvisories', None); task.pop('_projectOverlapKeys', None)
    changed_paths = list(task.pop('_projectChangedPaths', []) or ())
    try:
        run_matching_checkers(project_path, changed_paths, user_id=_owner(task), work_id=work_id)
    except Exception as exc:
        logger.debug('[ProjectBrain] automatic checker run failed soft: %s', exc)
    return status


def _conversation_titles(conversation_ids: list[str], *, user_id: int) -> dict[str, str]:
    ids = sorted({str(c or '').strip() for c in conversation_ids if str(c or '').strip()})
    if not ids:
        return {}
    try:
        from lib.conversations.repository import list_conversations
        snaps = list_conversations(user_id=int(user_id), ids=ids, include_messages=False)
    except Exception as exc:
        logger.debug('[ProjectBrain] worker title lookup skipped: %s', exc)
        return {}
    return {str(s.get('id')): t for s in (snaps or ())
            if s.get('id') and (t := _first_line(s.get('title'), 80))}


def _render_work_result_lines(entry: dict, *, work_by_id: dict[str, dict], titles: dict[str, str], viewer_conversation_id: str) -> list[str]:
    return _rb.invoke('project_domain', 'render_work_result_lines',
        entry=entry, work_by_id=work_by_id, titles=titles, viewer_conversation_id=str(viewer_conversation_id or ''))


def _task_matches_project_context(task: dict, conversation_id: str, *, user_id: int) -> bool:
    try:
        return _owner(task) == int(user_id) and (not task.get('convId') or task['convId'] == conversation_id)
    except (TypeError, ValueError):
        return False


def _is_available_project_coordinator(project_key: str, conversation_id: str, *, user_id: int) -> bool:
    if not (project_key and conversation_id):
        return False
    try:
        from .project_coordination import ProjectCoordinationRepository
        b = ProjectCoordinationRepository(user_id).read(project_key)
        return b.get('projectPath') == project_key and b.get('conversationId') == conversation_id and b.get('availability') == 'available'
    except Exception as exc:
        logger.debug('[ProjectBrain] coordinator lookup failed closed: %s', exc)
        return False


def prepare_project_context(project_path: str, conversation_id: str, *, user_id: int,
                            task: dict | None = None, live_conversations: Mapping[str, object] | None = None) -> str:
    project_key = normalize_project_path(project_path)
    if task is not None:
        task.pop('_projectNarrativeDelivery', None)
        if not _task_matches_project_context(task, conversation_id, user_id=user_id):
            return ''
    if not _is_available_project_coordinator(project_key, conversation_id, user_id=user_id):
        return ''
    page = get_storage_client(write=True).command('project_brain.cursor.prepare', {
        'owner_user_id': int(user_id), 'project_key': project_key,
        'conversation_id': conversation_id, 'limit': 12, 'token_budget': 900}, None)
    projection, entries = read_projection(project_key, user_id=user_id), list(page.get('entries') or ())
    if not entries:
        return ''
    titles = _conversation_titles([str(i.get('conversationId') or '') for i in entries if i.get('kind') == 'work_result'], user_id=user_id)
    rendered = _rb.invoke('project_domain', 'render_project_context',
        projection=projection, entries=entries, titles=titles, viewer_conversation_id=str(conversation_id or ''),
        live_conversations=list(live_conversations.keys()) if live_conversations is not None else None)
    if task is not None:
        task['_projectNarrativeDelivery'] = {
            'projectPath': project_key, 'conversationId': conversation_id,
            'fromSequence': int(page.get('fromSequence') or 0), 'toSequence': int(page.get('toSequence') or 0),
            'deliveryToken': str(page.get('deliveryToken') or ''), 'userId': int(user_id)}
    return rendered


def confirm_project_context_delivery(task: dict) -> bool:
    pending = task.pop('_projectNarrativeDelivery', None)
    if not isinstance(pending, dict) or not pending.get('deliveryToken'):
        return False
    if (not _task_matches_project_context(task, pending.get('conversationId') or '', user_id=pending.get('userId'))
            or not _is_available_project_coordinator(pending.get('projectPath') or '', pending.get('conversationId') or '', user_id=pending.get('userId'))):
        return False
    from lib.agent_core.store import get_conversation_store
    return get_conversation_store().confirm_project_context_delivery(pending)


def register_checker(project_path: str, definition: dict, *, user_id: int) -> dict:
    norm = _rb.invoke('project_domain', 'validate_checker_definition', definition=definition)
    digest = hashlib.sha256(repr(norm).encode()).hexdigest()[:24]
    _command('project_brain.checker.register', project_path, user_id=user_id,
             command_id=f"project-checker-register:{norm['checkerId']}:{norm['version']}:{digest}", definition=norm)
    return norm


def _checker_definition(project_path: str, checker_id: str, version: int, *, user_id: int) -> dict:
    defn = next((i for i in checker_catalog(project_path, user_id=user_id)['items']
                 if i.get('checkerId') == checker_id and int(i.get('version') or 0) == int(version)), None)
    if defn is None:
        raise ValueError('unknown checker version')
    return defn


def _checker_cwd(project_path: str, cwd: str) -> Path:
    root, target = Path(project_path).resolve(), (Path(project_path).resolve() / (cwd or '.')).resolve()
    try:
        target.relative_to(root)
    except ValueError as exc:
        raise ValueError('checker cwd must stay inside the project') from exc
    if not target.is_dir():
        raise ValueError('checker cwd does not exist')
    return target


def run_checker(project_path: str, checker_id: str, version: int, *, user_id: int,
                work_id: str = '', decision_id: str = '', reason: str = 'manual') -> dict:
    defn = _checker_definition(project_path, checker_id, version, user_id=user_id)
    started, timed_out, exit_code, output, error = time.monotonic(), False, None, '', ''
    try:
        cwd, env = str(_checker_cwd(project_path, defn.get('cwd') or '.')), inherited_child_environment()
        proc = subprocess.Popen(work_process_argv(defn['argv'], cwd=cwd, env=env), cwd=cwd, env=env,
                                shell=False, stdout=subprocess.PIPE, stderr=subprocess.STDOUT,
                                start_new_session=(os.name == 'posix'))
        retained = bytearray()
        def _drain() -> None:
            assert proc.stdout is not None
            while chunk := proc.stdout.read(8192):
                if len(retained) < _MAX_CHECKER_OUTPUT_BYTES:
                    retained.extend(chunk[:_MAX_CHECKER_OUTPUT_BYTES - len(retained)])
        drain = threading.Thread(target=_drain, name='project-checker-output', daemon=True)
        drain.start()
        try:
            exit_code = int(proc.wait(timeout=int(defn['timeoutMs']) / 1000))
        except subprocess.TimeoutExpired:
            timed_out, error = True, 'checker timed out'
            if os.name == 'posix':
                try:
                    os.killpg(proc.pid, signal.SIGKILL)
                except ProcessLookupError:
                    pass
            else:
                proc.kill()
            proc.wait()
        finally:
            drain.join(timeout=2.0)
            if drain.is_alive():
                proc.kill(); drain.join(timeout=1.0)
        output = retained.decode('utf-8', 'replace')[:_MAX_CHECKER_OUTPUT_CHARS]
    except (OSError, ValueError) as exc:
        error = str(exc)[:1000]
    result = _rb.invoke('domain_batch2_ops', 'build_checker_result',
        checker_id=checker_id, version=int(version), label=defn.get('label') or '',
        timed_out=timed_out, error=error, exit_code=exit_code,
        duration_ms=max(0, int((time.monotonic() - started) * 1000)),
        reason=reason, output=output, work_id=work_id, timestamp=int(time.time() * 1000))
    _command('project_brain.checker.result', project_path, user_id=user_id,
             command_id=f'project-checker-run:{uuid.uuid4().hex}', result=result, decision_id=decision_id)
    return result


def run_matching_checkers(project_path: str, changed_paths: list[str], *, user_id: int, work_id: str = '') -> list[dict]:
    if not changed_paths:
        return []
    matched = _rb.invoke('domain_batch2_ops', 'match_checker_globs',
        changed_paths=list(changed_paths), definitions=_enabled_checker_definitions(project_path, user_id=user_id))
    return [run_checker(project_path, str(d['checkerId']), int(d['version']), user_id=user_id,
                        work_id=work_id, reason='changed_paths') for d in matched]


def run_all_enabled_checkers(project_path: str, *, user_id: int, work_id: str = '', reason: str = 'integration') -> list[dict]:
    return [run_checker(project_path, str(d['checkerId']), int(d['version']), user_id=user_id,
                        work_id=work_id, reason=reason) for d in _enabled_checker_definitions(project_path, user_id=user_id)]


def _enabled_checker_definitions(project_path: str, *, user_id: int) -> list[dict]:
    return _rb.invoke('project_domain', 'select_enabled_checkers', items=checker_catalog(project_path, user_id=user_id)['items'])


def promote_decision(project_path: str, *, decision_id: str, text: str, checker_id: str, checker_version: int,
                     source_conversation_id: str, source_turn_id: str, user_id: int) -> dict:
    did = str(decision_id or '').strip() or ('pd_' + uuid.uuid4().hex[:20])
    decision = _rb.invoke('conversations_ext', 'validate_promote_decision',
        decision_id=did, text=str(text or ''), checker_id=str(checker_id), checker_version=int(checker_version),
        source_conversation_id=str(source_conversation_id or ''), source_turn_id=str(source_turn_id or ''))
    _checker_definition(project_path, checker_id, checker_version, user_id=user_id)
    _command('project_brain.decision.promote', project_path, user_id=user_id,
             command_id=f"project-decision-promote:{decision['decisionId']}", decision=decision)
    return decision


def add_narrative(project_path: str, *, kind: str, text: str, user_id: int,
                  work_id: str = '', conversation_id: str = '', command_id: str = '') -> dict:
    cmd = _rb.invoke('domain_batch2_ops', 'build_narrative_command',
        kind=str(kind or ''), text=str(text or ''), work_id=str(work_id or ''),
        conversation_id=str(conversation_id or ''), command_id=str(command_id or ''), max_bytes=_MAX_NARRATIVE_BYTES)
    return _command('project_brain.narrative.add', project_path, user_id=user_id, **cmd)


def record_integration_failure(project_path: str, *, work_id: str, reason: str, user_id: int) -> None:
    cmd = _rb.invoke('domain_batch2_ops', 'build_integration_failure_narrative',
        work_id=str(work_id), reason=str(reason or ''), max_bytes=_MAX_NARRATIVE_BYTES)
    _command('project_brain.narrative.add', project_path, user_id=user_id,
             command_id=cmd['command_id'], kind='integration_failed', text=cmd['text'], work_id=work_id)


def record_integration_success(project_path: str, *, work_id: str, user_id: int) -> None:
    _command('project_brain.narrative.add', project_path, user_id=user_id,
             command_id=f'project-integration-complete:{work_id}', kind='integration_completed',
             text=f'Integration completed for {work_id}; candidate updated.', work_id=work_id)


def add_watch_item(project_path: str, *, kind: str, text: str, user_id: int, source_conversation_id: str = '') -> dict:
    item_id = 'pw_' + uuid.uuid4().hex[:20]
    item = _rb.invoke('conversations_ext', 'validate_watch_add',
        item_id=item_id, kind=str(kind or 'concern'), text=str(text or ''),
        source_conversation_id=str(source_conversation_id or ''), now_ms=int(time.time() * 1000))
    _command('project_brain.watch.add', project_path, user_id=user_id,
             command_id=f'project-watch-add:{item_id}', item=item)
    return item


def update_watch_item(project_path: str, item_id: str, *, user_id: int, text: str | None = None,
                      status: str | None = None, latest_result: dict | None = None) -> dict:
    cur = next((i for i in watch_projection(project_path, user_id=user_id)['items'] if i.get('id') == item_id), None)
    item = _rb.invoke('conversations_ext', 'validate_watch_update',
        current=cur, text=str(text) if text is not None else None, status=status,
        latest_result=dict(latest_result) if latest_result is not None else None, now_ms=int(time.time() * 1000))
    _command('project_brain.watch.update', project_path, user_id=user_id,
             command_id=f'project-watch-update:{item_id}:{uuid.uuid4().hex}', item=item)
    return item


def delete_watch_item(project_path: str, item_id: str, *, user_id: int) -> None:
    _command('project_brain.watch.delete', project_path, user_id=user_id,
             command_id=f'project-watch-delete:{item_id}', item_id=item_id)


__all__ = [
    'WORK_TERMINAL_STATUSES', 'add_narrative', 'add_watch_item', 'board_projection',
    'charter_projection', 'checker_catalog', 'confirm_project_context_delivery',
    'delete_watch_item', 'deterministic_work_id', 'ensure_work_item', 'feed_projection',
    'note_file_signal', 'note_isolated_workspace_signal', 'note_todo_signal',
    'prepare_project_context', 'promote_decision', 'queue_radar_notices',
    'read_projection', 'record_integration_failure', 'record_integration_success',
    'register_checker', 'run_all_enabled_checkers', 'run_checker',
    'run_matching_checkers', 'settle_work_item', 'status_projection',
    'update_watch_item', 'watch_projection',
]
