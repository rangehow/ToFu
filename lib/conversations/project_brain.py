"""Signal-driven Project Brain application boundary.

Entry points cover automatic work derivation, read-only projections, prompt
context, versioned checkers, human decision promotion, Watch maintenance, and
ephemeral path-overlap advisories.  Durable state is exclusively owned by the
Sidecar ``project_brain.*`` semantic operations.
"""

from __future__ import annotations

from collections import deque
from collections.abc import Mapping
from contextvars import copy_context
from fnmatch import fnmatch
import hashlib
import os
from pathlib import Path
import signal
import subprocess
import threading
import time
import uuid
from typing import Any

from lib.conversations import _rust_bridge as _rb
from lib.log import get_logger
from lib.runtime.work_process_priority import work_process_argv
from lib.tools.process_environment import inherited_child_environment

from .project_identity import normalize_project_path, project_channel_key


logger = get_logger(__name__)

WORK_TRIGGER_TODO = 'todo_write'
WORK_TRIGGER_FILE = 'file_write'
WORK_TRIGGER_ISOLATED = 'isolated_workspace'
WORK_TERMINAL_STATUSES = frozenset({'completed', 'failed', 'cancelled', 'interrupted'})

_TITLE_PATH = 100
_TITLE_REQUEST = 200
_TITLE_GOAL = 300
_TITLE_TODO_UNFINISHED = 400
_TITLE_TODO_ACTIVE = 500

_WRITE_TOOLS = frozenset({
    'write_file', 'edit_file', 'apply_diff', 'apply_diffs',
    'insert_content', 'insert_contents',
})
_MAX_CHECKER_OUTPUT_CHARS = 4000
_MAX_CHECKER_OUTPUT_BYTES = _MAX_CHECKER_OUTPUT_CHARS * 4
_MAX_NARRATIVE_BYTES = 720
_work_signal_lock = threading.Lock()
# Write signals run beside the agent instead of inside its write tool: one
# ordered lane per live task, removed once drained (schedule_file_signal).
_signal_lanes_lock = threading.Lock()
_signal_lanes: dict[int, '_SignalLane'] = {}
_signal_executor = None


def get_storage_client(*, write: bool = False):
    # Imported on use: transient signals reach this module and return before
    # storage, and the storage-free agent wheel does not ship lib.storage.
    from lib.storage import get_storage_client as storage_client
    return storage_client(write=write)


def _owner(task: dict) -> int:
    from lib.tasks_pkg.manager import task_user_id
    return int(task_user_id(task))


def _command(
    operation: str,
    project_path: str,
    *,
    user_id: int,
    command_id: str,
    **payload: Any,
) -> dict:
    project_key = normalize_project_path(project_path)
    result = get_storage_client(write=True).command(
        operation,
        {
            'owner_user_id': int(user_id),
            'project_key': project_key,
            **payload,
        },
        command_id,
    )
    hint = (result or {}).get('pushHint') if isinstance(result, dict) else None
    if hint:
        _push_project_hint(project_key, int(user_id), dict(hint))
    return result or {}


def _push_project_hint(project_key: str, user_id: int, hint: dict) -> None:
    try:
        from lib.agent_core.push import push_event
        push_event(
            'project', project_channel_key(project_key), hint,
            user_id=int(user_id),
        )
    except Exception as exc:
        logger.debug('[ProjectBrain] push hint skipped: %s', exc)


def read_projection(project_path: str, *, user_id: int) -> dict:
    project_key = normalize_project_path(project_path)
    if not project_key:
        return {
            'version': 1, 'projectKey': '', 'headSequence': 0,
            'checkpointSequence': 0, 'workItems': [], 'narratives': [],
            'charter': {'decisions': []}, 'checkers': [], 'watch': [],
        }
    return get_storage_client().query(
        'project_brain.get', {
            'owner_user_id': int(user_id), 'project_key': project_key,
        })


def board_projection(project_path: str, *, user_id: int) -> dict:
    projection = read_projection(project_path, user_id=user_id)
    return _rb.invoke('project_domain', 'project_board_projection', projection=projection)


def feed_projection(
    project_path: str,
    *,
    user_id: int,
    since_sequence: int = 0,
    limit: int = 100,
) -> dict:
    projection = read_projection(project_path, user_id=user_id)
    return _rb.invoke('project_domain', 'project_feed_projection',
        projection=projection, since_sequence=int(since_sequence or 0), limit=int(limit or 100),
    )


def status_projection(project_path: str, *, user_id: int) -> dict:
    projection = read_projection(project_path, user_id=user_id)
    return _rb.invoke('project_domain', 'project_status_projection', projection=projection)


def charter_projection(project_path: str, *, user_id: int) -> dict:
    projection = read_projection(project_path, user_id=user_id)
    return {
        'project': projection.get('projectKey') or '',
        'decisions': list((projection.get('charter') or {}).get('decisions') or ()),
    }


def checker_catalog(project_path: str, *, user_id: int) -> dict:
    projection = read_projection(project_path, user_id=user_id)
    return _rb.invoke('project_domain', 'project_checker_catalog', projection=projection)


def watch_projection(project_path: str, *, user_id: int) -> dict:
    projection = read_projection(project_path, user_id=user_id)
    return {'project': projection.get('projectKey') or '',
            'items': list(projection.get('watch') or ())}


def deterministic_work_id(task_id: str) -> str:
    return _rb.invoke('project_domain', 'deterministic_work_id', task_id=str(task_id))


def _first_line(value: Any, limit: int = 500) -> str:
    return _rb.invoke('text', 'first_line', text=str(value or ''), limit=int(limit))


def _bounded_utf8(value: Any, max_bytes: int) -> str:
    return _rb.invoke('text', 'bounded_utf8', text=str(value or ''), max_bytes=int(max_bytes))


def _title_candidate(
    task: dict,
    *,
    todos: list[dict] | None = None,
    first_path: str = '',
) -> tuple[str, int]:
    config = task.get('config') if isinstance(task.get('config'), dict) else {}
    goal = task.get('_goal') if isinstance(task.get('_goal'), dict) else {}
    slim_task = {
        '_todos': [item for item in (task.get('_todos') or ()) if isinstance(item, dict)],
        'goalTitle': task.get('goalTitle'),
        'config': {'goalTitle': config.get('goalTitle')},
        '_goal': {'title': goal.get('title')},
        'lastUserQuery': task.get('lastUserQuery'),
    }
    res = _rb.invoke('project_domain', 'title_candidate',
        task=slim_task, todos=[item for item in todos if isinstance(item, dict)] if todos else None,
        first_path=str(first_path or ''),
    )
    return res['title'], res['priority']


def ensure_work_item(
    task: dict,
    project_path: str,
    *,
    trigger: str,
    todos: list[dict] | None = None,
    first_path: str = '',
) -> str:
    if not project_path or task.get('_transientRuntime'):
        return ''
    task_id = str(task.get('id') or '').strip()
    conversation_id = str(task.get('convId') or '').strip()
    if not (task_id and conversation_id):
        return ''
    from lib.tasks_pkg.workspace_delivery import canonical_work_path
    project_path = canonical_work_path(task, project_path)
    work_id = deterministic_work_id(task_id)
    title, priority = _title_candidate(
        task, todos=todos, first_path=first_path)
    if not task.get('_projectWorkId'):
        # todo_write and a write result can arrive on adjacent runtime paths.
        # Serialize only the one first-signal decision so their differing
        # trigger/title payloads cannot race under the same command receipt.
        with _work_signal_lock:
            if not task.get('_projectWorkId'):
                now_ms = int(time.time() * 1000)
                item = {
                    'id': work_id,
                    'taskId': task_id,
                    'conversationId': conversation_id,
                    'title': title,
                    'trigger': trigger,
                    'status': 'active',
                    'changedPaths': [],
                    'artifacts': [],
                    'resultSummary': '',
                    'startedAt': now_ms,
                    'finishedAt': None,
                    '_titlePriority': priority,
                    '_titleRefined': False,
                }
                _command(
                    'project_brain.work.start', project_path,
                    user_id=_owner(task),
                    command_id=f'project-work-start:{work_id}',
                    work_item=item, timestamp=now_ms,
                )
                task['_projectWorkId'] = work_id
                task['_projectWorkTitlePriority'] = priority
                task['_projectWorkPath'] = normalize_project_path(project_path)
    if (task.get('_projectWorkId')
          and priority > int(task.get('_projectWorkTitlePriority') or 0)
          and not task.get('_projectWorkTitleRefined')):
        result = _command(
            'project_brain.work.refine', project_path,
            user_id=_owner(task),
            command_id=f'project-work-refine:{work_id}',
            work_id=work_id, title=title, title_priority=priority,
        )
        if (result.get('event') or {}).get('kind') == 'work_title_refined':
            task['_projectWorkTitlePriority'] = priority
            task['_projectWorkTitleRefined'] = True
    return work_id


def note_todo_signal(
    task: dict,
    project_path: str,
    todos: list[dict],
    *,
    accepted: bool,
) -> str:
    if not accepted:
        return ''
    return ensure_work_item(
        task, project_path, trigger=WORK_TRIGGER_TODO, todos=todos)


def note_isolated_workspace_signal(task: dict, project_path: str) -> str:
    """Create work at physical start when its deterministic workspace exists."""
    if not project_path or task.get('_transientRuntime'):
        return ''
    task_id = str(task.get('id') or '').strip()
    if not task_id:
        return ''
    from lib.tasks_pkg.workspace_delivery import admitted_checkout_root, canonical_work_path
    if (task.get('_workspaceDelivery') or {}).get('repositories'):
        return ensure_work_item(
            task, canonical_work_path(task, project_path), trigger=WORK_TRIGGER_ISOLATED)
    checkout_root = admitted_checkout_root(task, project_path)
    if checkout_root == '':
        return ''  # Admission found no checkout, so no isolated workspace of it exists.
    from lib.integration_control import has_active_workspace_for_work

    work_id = deterministic_work_id(task_id)
    if not has_active_workspace_for_work(
            project_path, work_id, user_id=_owner(task), checkout_root=checkout_root or ''):
        return ''
    return ensure_work_item(
        task, project_path, trigger=WORK_TRIGGER_ISOLATED)


def _normalize_changed_path(project_path: str, path: str) -> str:
    raw = str(path or '').strip()
    if not raw:
        return ''
    project = Path(normalize_project_path(project_path))
    candidate = Path(os.path.expanduser(raw))
    if candidate.is_absolute():
        try:
            raw = str(candidate.resolve().relative_to(project.resolve()))
        except (OSError, ValueError):
            raw = str(candidate.resolve())
    return raw.replace('\\', '/').strip('/')[:4096]


def changed_paths_from_tool(
    fn_name: str,
    fn_args: dict,
    meta: dict | None,
    project_path: str,
) -> list[str]:
    paths: list[str] = []
    if isinstance(meta, dict):
        for item in meta.get('fileChanges') or ():
            if isinstance(item, dict):
                paths.append(str(item.get('path') or ''))
    if fn_name in _WRITE_TOOLS:
        if fn_args.get('path'):
            paths.append(str(fn_args.get('path') or ''))
        for item in fn_args.get('edits') or ():
            if isinstance(item, dict) and item.get('path'):
                paths.append(str(item.get('path') or ''))
    normalized = [_normalize_changed_path(project_path, path) for path in paths]
    return list(dict.fromkeys(path for path in normalized if path))


def _tool_succeeded(tool_content: Any) -> bool:
    payload = tool_content if isinstance(tool_content, dict) else str(tool_content or '')
    return bool(_rb.invoke('project_domain', 'tool_succeeded', tool_content=payload))


def note_file_signal(
    task: dict,
    project_path: str,
    *,
    fn_name: str,
    fn_args: dict,
    tool_content: Any,
    meta: dict | None = None,
) -> str:
    paths = changed_paths_from_tool(fn_name, fn_args, meta, project_path)
    if not paths or not _tool_succeeded(tool_content):
        return ''
    return _apply_file_signal(task, project_path, paths, meta)


def _apply_file_signal(task: dict, project_path: str, paths: list[str],
                       meta: dict | None) -> str:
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


def schedule_file_signal(
    task: dict,
    project_path: str,
    *,
    fn_name: str,
    fn_args: dict,
    tool_content: Any,
    meta: dict | None = None,
) -> None:
    """Run a successful write's signal after the write tool returns.

    Owner decision 2026-11-11: no write waits for the radar's Git queries or
    the work-change record (both advisory or receipt-backed). Signals of one
    task run in order on a shared demand executor with the caller's context;
    terminal settlement waits for them (``flush_file_signals``).
    """
    paths = changed_paths_from_tool(fn_name, fn_args, meta, project_path)
    if not paths or not _tool_succeeded(tool_content):
        return
    context = copy_context()
    snapshot = dict(meta) if isinstance(meta, dict) else None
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
            # Interpreter shutdown refuses new workers: run the lane here.
            _drain_signal_lane(key, lane)


def _file_signal_executor():
    global _signal_executor
    with _signal_lanes_lock:
        if _signal_executor is None:
            from lib.observability import InstrumentedThreadPoolExecutor
            _signal_executor = InstrumentedThreadPoolExecutor(
                max_workers=1, metric_pool='write-signal',
                thread_name_prefix='write-signal')
        return _signal_executor


def _drain_signal_lane(key: int, lane: _SignalLane) -> None:
    finished = False
    try:
        while True:
            with _signal_lanes_lock:
                if not lane.jobs:
                    # Emptiness and removal share one hold, so no job joins a
                    # retired lane. The lane holds its task until here, which
                    # keeps the id key unique.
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
            # An escaping BaseException drops the advisory remainder but never
            # strands a settlement waiting in flush_file_signals.
            with _signal_lanes_lock:
                if _signal_lanes.get(key) is lane:
                    del _signal_lanes[key]
                lane.drained.set()


def flush_file_signals(task: dict) -> None:
    """Wait until TASK's scheduled write signals ran (terminal settlement)."""
    with _signal_lanes_lock:
        lane = _signal_lanes.get(id(task))
    if lane is not None:
        lane.drained.wait()


def _record_work_change(task: dict, project_path: str, paths: list[str],
                        meta: dict | None) -> str:
    work_id = ensure_work_item(
        task, project_path, trigger=WORK_TRIGGER_FILE, first_path=paths[0])
    if not work_id:
        return ''
    artifacts = []

    project_path = task.get('_projectWorkPath') or project_path
    if isinstance(meta, dict) and meta.get('artifactId'):
        artifacts.append({
            'id': str(meta.get('artifactId') or ''),
            'title': str(meta.get('artifactTitle') or ''),
            'format': str(meta.get('artifactFormat') or ''),
            'path': paths[0],
        })
    digest = hashlib.sha256(
        '\0'.join([work_id, *paths, repr(artifacts)]).encode('utf-8')
    ).hexdigest()[:24]
    command_id = f'project-work-change:{work_id}:{digest}'
    # The command is receipt-backed: resending an acknowledged id only replays
    # its recorded outcome, so repeated edits of the same file skip the round trip.
    acknowledged = task.setdefault('_projectWorkChangeCommands', [])
    if command_id not in acknowledged:
        _command(
            'project_brain.work.change', project_path,
            user_id=_owner(task),
            command_id=command_id,
            work_id=work_id, changed_paths=paths, artifacts=artifacts,
        )
        acknowledged.append(command_id)
    task['_projectChangedPaths'] = list(dict.fromkeys(
        [*(task.get('_projectChangedPaths') or ()), *paths]))
    return work_id


def _queue_radar_advice(task: dict, project_path: str,
                        advice: list[tuple[str, str]], path: str) -> None:
    if not advice:
        return
    from lib.project_mod.integration_radar import queue_transient_advisories
    queued = queue_transient_advisories(task, advice)
    if any(queued) and project_path:
        _push_project_hint(normalize_project_path(project_path), _owner(task), {
            'type': 'path_overlap', 'path': path,
            'taskIds': [str(task.get('id') or '')],
        })


def _note_integration_radar(task: dict, bound_root: str, changed_paths: list[str]) -> None:
    """Queue integration-radar advice about other unlanded work on these files.

    BOUND_ROOT is the root the write resolved against (an isolated task's own
    checkout), so each path is attributed to the checkout it was written in.
    """
    if task.get('_transientRuntime'):
        return
    try:
        from lib.project_mod.integration_radar import note_writes
        advice = note_writes(task, bound_root, changed_paths)
    except Exception as exc:
        logger.debug('[ProjectBrain] integration radar failed soft: %s', exc)
        return
    _queue_radar_advice(task, task.get('_projectWorkPath') or bound_root,
                        advice, changed_paths[0])


def queue_radar_notices(task: dict) -> None:
    """Move notices other writers and landings left for this conversation into its advice.

    Agent core's inbox drain must not import this host module, so the task-local
    queueing lives in the radar; this wrapper adds the UI hint on the host side.
    """
    from lib.project_mod.integration_radar import queue_radar_notices as queue
    before = len(task.get('_projectOverlapAdvisories') or ())
    queue(task)
    project_path = str((task.get('config') or {}).get('projectPath') or '')
    if project_path and len(task.get('_projectOverlapAdvisories') or ()) > before:
        _push_project_hint(normalize_project_path(project_path), _owner(task), {
            'type': 'path_overlap', 'path': '',
            'taskIds': [str(task.get('id') or '')],
        })


def _compose_work_result_summary(task: dict, *, result_summary: str = '') -> str:
    """Compose the durable work-result summary for settlement."""
    try:
        from lib.tools.todo import todo_state_from_task
        todos = [item for item in (todo_state_from_task(task).get('todos') or ())
                 if isinstance(item, dict)]
    except Exception as _e:
        logger.debug('compose work result summary failed: %s', _e)
        todos = []
    return _rb.invoke('project_domain', 'compose_work_result_summary',
        result_summary=str(result_summary or ''), error_text=str(task.get('error') or ''),
        content_text=str(task.get('content') or ''), todos=todos,
    )


def settle_work_item(
    task: dict,
    project_path: str,
    *,
    result_summary: str = '',
) -> str:
    from lib.tasks_pkg.workspace_delivery import (
        settle_task_workspaces, work_result_summary, workspace_outcome,
    )
    # This callback precedes commit-round admission; persist terminal intent
    # even for failed/cancelled work, never infer publication from work.finish.
    settle_task_workspaces(task, project_path)
    work_id = str(task.get('_projectWorkId') or '')
    if not work_id:
        return ''
    project_path = task.get('_projectWorkPath') or project_path
    # A restart drain (server_shutdown) is 'interrupted', never a Stop: the
    # resumed attempt is a new task with its own work item.
    status = workspace_outcome(dict(task, status=task.get('status') or 'done'))
    summary = _compose_work_result_summary(
        task, result_summary=result_summary)
    delivery_summary = work_result_summary(task)
    if delivery_summary:
        summary = _bounded_utf8(summary, _MAX_NARRATIVE_BYTES - len(delivery_summary.encode('utf-8')) - 2)
        summary = (summary + '\n' + delivery_summary).strip()
    try:
        _command(
            'project_brain.work.finish', project_path,
            user_id=_owner(task), command_id=f'project-work-finish:{work_id}',
            work_id=work_id, status=status, result_summary=summary,
        )
    except Exception as exc:
        if status != 'interrupted' or _OLD_ENGINE_STATUS_REFUSAL not in str(exc):
            raise
        # Engines deploy only once certified, possibly after this code: a
        # store that predates 'interrupted' records the drain as cancelled
        # rather than leaving the item active, and the boot repair
        # (project_brain_startup) relabels it once the store accepts it.
        status = 'cancelled'
        _command(
            'project_brain.work.finish', project_path,
            user_id=_owner(task),
            command_id=f'project-work-finish:{work_id}:pre-interrupted-store',
            work_id=work_id, status=status, result_summary=summary,
        )
    # End-of-task cleanup is deliberately in-memory only.  An advisory that
    # missed the next model round is discarded, never converted to history.
    task.pop('_projectOverlapAdvisories', None)
    task.pop('_projectOverlapKeys', None)
    changed_paths = list(task.pop('_projectChangedPaths', []) or ())
    try:
        run_matching_checkers(
            project_path, changed_paths, user_id=_owner(task), work_id=work_id)
    except Exception as exc:
        logger.debug('[ProjectBrain] automatic checker run failed soft: %s', exc)
    return status


def _conversation_titles(
    conversation_ids: list[str],
    *,
    user_id: int,
) -> dict[str, str]:
    """Resolve display titles for narrative worker conversations.

    Best-effort: a lookup failure degrades to bare conversation IDs, never
    to withheld narrative.
    """
    ids = sorted({
        str(cid or '').strip() for cid in conversation_ids
        if str(cid or '').strip()
    })
    if not ids:
        return {}
    try:
        from lib.conversations.repository import list_conversations
        snapshots = list_conversations(
            user_id=int(user_id), ids=ids, include_messages=False)
    except Exception as exc:
        logger.debug('[ProjectBrain] worker title lookup skipped: %s', exc)
        return {}
    titles: dict[str, str] = {}
    for snapshot in snapshots or ():
        conversation_id = str(snapshot.get('id') or '')
        title = _first_line(snapshot.get('title'), 80)
        if conversation_id and title:
            titles[conversation_id] = title
    return titles


_OLD_ENGINE_STATUS_REFUSAL = 'Invalid Project work terminal status'

_WORK_RESULT_VERBS = {
    'completed': '完成了',
    'failed': '未能完成',
    'cancelled': '已取消',
    'interrupted': '已中断·重启后继续',
}

_NARRATIVE_KIND_LABELS = {
    'decision': '项目决策',
    'note': '备注',
}


def _render_work_result_lines(
    entry: dict,
    *,
    work_by_id: dict[str, dict],
    titles: dict[str, str],
    viewer_conversation_id: str,
) -> list[str]:
    """Render one work_result narrative row as one plain-language line."""
    return _rb.invoke('project_domain', 'render_work_result_lines',
        entry=entry, work_by_id=work_by_id, titles=titles,
        viewer_conversation_id=str(viewer_conversation_id or ''),
    )


def _task_matches_project_context(
    task: dict, conversation_id: str, *, user_id: int,
) -> bool:
    try:
        return (_owner(task) == int(user_id)
                and (not task.get('convId')
                     or task['convId'] == conversation_id))
    except (TypeError, ValueError):
        return False


def _is_available_project_coordinator(
    project_key: str, conversation_id: str, *, user_id: int,
) -> bool:
    """Use the existing binding authority; lookup failure never grants access."""
    if not (project_key and conversation_id):
        return False
    try:
        from .project_coordination import ProjectCoordinationRepository
        binding = ProjectCoordinationRepository(user_id).read(project_key)
        return (
            binding.get('projectPath') == project_key
            and binding.get('conversationId') == conversation_id
            and binding.get('availability') == 'available'
        )
    except Exception as exc:
        logger.debug('[ProjectBrain] coordinator lookup failed closed: %s', exc)
        return False


def prepare_project_context(
    project_path: str,
    conversation_id: str,
    *,
    user_id: int,
    task: dict | None = None,
    live_conversations: Mapping[str, object] | None = None,
) -> str:
    """The next unseen narrative page with the project's state, for the bound Coordinator only.

    ``live_conversations`` names the conversations running now (the composer's
    presence read). Active work lists only work items of those, one per
    conversation: a work item's ``active`` status alone can outlive its task
    when its finish signal was lost. Without that read, Active work is omitted.
    """
    project_key = normalize_project_path(project_path)
    # Discard any uncommitted prior page, including when this conversation
    # has become a worker. It must not be ACKed by a later successful call.
    if task is not None:
        task.pop('_projectNarrativeDelivery', None)
        if not _task_matches_project_context(
                task, conversation_id, user_id=user_id):
            return ''
    if not _is_available_project_coordinator(
            project_key, conversation_id, user_id=user_id):
        return ''
    page = get_storage_client(write=True).command(
        'project_brain.cursor.prepare', {
            'owner_user_id': int(user_id), 'project_key': project_key,
            'conversation_id': conversation_id, 'limit': 12,
            'token_budget': 900,
        }, None,
    )
    projection = read_projection(project_key, user_id=user_id)
    entries = list(page.get('entries') or ())
    if not entries:
        return ''
    titles = _conversation_titles(
        [
            str(item.get('conversationId') or '')
            for item in entries
            if item.get('kind') == 'work_result'
        ],
        user_id=user_id,
    )
    rendered = _rb.invoke('project_domain', 'render_project_context',
        projection=projection, entries=entries, titles=titles,
        viewer_conversation_id=str(conversation_id or ''),
        live_conversations=list(live_conversations.keys())
                               if live_conversations is not None else None,
    )
    if task is not None:
        task['_projectNarrativeDelivery'] = {
            'projectPath': project_key,
            'conversationId': conversation_id,
            'fromSequence': int(page.get('fromSequence') or 0),
            'toSequence': int(page.get('toSequence') or 0),
            'deliveryToken': str(page.get('deliveryToken') or ''),
            'userId': int(user_id),
        }
    return rendered


def confirm_project_context_delivery(task: dict) -> bool:
    pending = task.pop('_projectNarrativeDelivery', None)
    if not isinstance(pending, dict) or not pending.get('deliveryToken'):
        return False
    if (not _task_matches_project_context(
            task, pending.get('conversationId') or '',
            user_id=pending.get('userId'))
            or not _is_available_project_coordinator(
                pending.get('projectPath') or '',
                pending.get('conversationId') or '',
                user_id=pending.get('userId'))):
        return False
    from lib.agent_core.store import get_conversation_store
    return get_conversation_store().confirm_project_context_delivery(pending)


def register_checker(
    project_path: str,
    definition: dict,
    *,
    user_id: int,
) -> dict:
    normalized = _rb.invoke('project_domain', 'validate_checker_definition', definition=definition)
    digest = hashlib.sha256(repr(normalized).encode()).hexdigest()[:24]
    _command(
        'project_brain.checker.register', project_path,
        user_id=user_id,
        command_id=f"project-checker-register:{normalized['checkerId']}:{normalized['version']}:{digest}",
        definition=normalized,
    )
    return normalized


def _checker_definition(
    project_path: str,
    checker_id: str,
    version: int,
    *,
    user_id: int,
) -> dict:
    catalog = checker_catalog(project_path, user_id=user_id)['items']
    definition = next((item for item in catalog
                       if item.get('checkerId') == checker_id
                       and int(item.get('version') or 0) == int(version)), None)
    if definition is None:
        raise ValueError('unknown checker version')
    return definition


def _checker_cwd(project_path: str, cwd: str) -> Path:
    root = Path(project_path).resolve()
    target = (root / (cwd or '.')).resolve()
    try:
        target.relative_to(root)
    except ValueError as exc:
        raise ValueError('checker cwd must stay inside the project') from exc
    if not target.is_dir():
        raise ValueError('checker cwd does not exist')
    return target


def run_checker(
    project_path: str,
    checker_id: str,
    version: int,
    *,
    user_id: int,
    work_id: str = '',
    decision_id: str = '',
    reason: str = 'manual',
) -> dict:
    definition = _checker_definition(
        project_path, checker_id, version, user_id=user_id)
    started = time.monotonic()
    timed_out = False
    exit_code: int | None = None
    output = ''
    error = ''
    try:
        checker_cwd = str(_checker_cwd(project_path, definition.get('cwd') or '.'))
        environment = inherited_child_environment()
        process = subprocess.Popen(
            work_process_argv(definition['argv'], cwd=checker_cwd, env=environment),
            cwd=checker_cwd,
            env=environment,
            shell=False,
            stdout=subprocess.PIPE,
            stderr=subprocess.STDOUT,
            start_new_session=(os.name == 'posix'),
        )
        retained = bytearray()

        def _drain_output() -> None:
            assert process.stdout is not None
            while True:
                chunk = process.stdout.read(8192)
                if not chunk:
                    return
                if len(retained) < _MAX_CHECKER_OUTPUT_BYTES:
                    remaining = _MAX_CHECKER_OUTPUT_BYTES - len(retained)
                    retained.extend(chunk[:remaining])

        drain = threading.Thread(
            target=_drain_output, name='project-checker-output', daemon=True)
        drain.start()
        try:
            exit_code = int(process.wait(
                timeout=int(definition['timeoutMs']) / 1000))
        except subprocess.TimeoutExpired:
            timed_out = True
            error = 'checker timed out'
            if os.name == 'posix':
                try:
                    os.killpg(process.pid, signal.SIGKILL)
                except ProcessLookupError:
                    pass
            else:
                process.kill()
            process.wait()
        finally:
            drain.join(timeout=2.0)
            if drain.is_alive():
                process.kill()
                drain.join(timeout=1.0)
        output = retained.decode('utf-8', 'replace')[:_MAX_CHECKER_OUTPUT_CHARS]
    except (OSError, ValueError) as exc:
        error = str(exc)[:1000]
    ok = not timed_out and not error and exit_code == 0
    duration_ms = max(0, int((time.monotonic() - started) * 1000))
    result = {
        'checkerRef': {'id': checker_id, 'version': int(version)},
        'label': definition.get('label') or checker_id,
        'ok': ok, 'exitCode': exit_code, 'timedOut': timed_out,
        'durationMs': duration_ms, 'reason': reason,
        'summary': ('passed' if ok else (error or f'exit code {exit_code}')),
        'output': output,
        'workId': work_id,
        'timestamp': int(time.time() * 1000),
    }
    run_id = uuid.uuid4().hex
    _command(
        'project_brain.checker.result', project_path,
        user_id=user_id,
        command_id=f'project-checker-run:{run_id}',
        result=result, decision_id=decision_id,
    )
    return result


def run_matching_checkers(
    project_path: str,
    changed_paths: list[str],
    *,
    user_id: int,
    work_id: str = '',
) -> list[dict]:
    if not changed_paths:
        return []
    results = []
    for definition in _enabled_checker_definitions(
            project_path, user_id=user_id):
        patterns = definition.get('pathGlobs') or ()
        if not any(fnmatch(path, pattern)
                   for path in changed_paths for pattern in patterns):
            continue
        results.append(run_checker(
            project_path, str(definition['checkerId']), int(definition['version']),
            user_id=user_id, work_id=work_id, reason='changed_paths'))
    return results


def run_all_enabled_checkers(
    project_path: str,
    *,
    user_id: int,
    work_id: str = '',
    reason: str = 'integration',
) -> list[dict]:
    results = []
    for definition in _enabled_checker_definitions(
            project_path, user_id=user_id):
        results.append(run_checker(
            project_path, str(definition['checkerId']),
            int(definition['version']), user_id=user_id,
            work_id=work_id, reason=reason))
    return results


def _enabled_checker_definitions(
    project_path: str,
    *,
    user_id: int,
) -> list[dict]:
    """Return only the newest version of each logical checker when enabled."""
    return _rb.invoke('project_domain', 'select_enabled_checkers',
        items=checker_catalog(project_path, user_id=user_id)['items'],
    )


def promote_decision(
    project_path: str,
    *,
    decision_id: str,
    text: str,
    checker_id: str,
    checker_version: int,
    source_conversation_id: str,
    source_turn_id: str,
    user_id: int,
) -> dict:
    did = str(decision_id or '').strip() or ('pd_' + uuid.uuid4().hex[:20])
    decision = _rb.invoke('conversations_ext', 'validate_promote_decision',
        decision_id=did, text=str(text or ''), checker_id=str(checker_id), checker_version=int(checker_version),
        source_conversation_id=str(source_conversation_id or ''), source_turn_id=str(source_turn_id or ''),
    )
    _checker_definition(
        project_path, checker_id, checker_version, user_id=user_id)
    _command(
        'project_brain.decision.promote', project_path,
        user_id=user_id,
        command_id=f"project-decision-promote:{decision['decisionId']}",
        decision=decision,
    )
    return decision


def add_narrative(
    project_path: str,
    *,
    kind: str,
    text: str,
    user_id: int,
    work_id: str = '',
    conversation_id: str = '',
    command_id: str = '',
) -> dict:
    """Append one important, bounded narrative result to the projection."""
    normalized_text = _bounded_utf8(text, _MAX_NARRATIVE_BYTES)
    if not normalized_text:
        raise ValueError('narrative text is required')
    identity = command_id or hashlib.sha256(
        f'{kind}\0{work_id}\0{conversation_id}\0{normalized_text}'.encode(
            'utf-8', 'replace')).hexdigest()[:24]
    return _command(
        'project_brain.narrative.add', project_path,
        user_id=user_id, command_id=f'project-narrative:{identity}',
        kind=str(kind or 'note')[:64], text=normalized_text,
        work_id=str(work_id or '')[:128],
        conversation_id=str(conversation_id or '')[:256],
    )


def record_integration_failure(
    project_path: str,
    *,
    work_id: str,
    reason: str,
    user_id: int,
) -> None:
    text = f'Integration failed for {work_id}: {str(reason or "unknown failure")[:3000]}'
    digest = hashlib.sha256(text.encode('utf-8')).hexdigest()[:24]
    _command(
        'project_brain.narrative.add', project_path,
        user_id=user_id,
        command_id=f'project-integration-narrative:{work_id}:{digest}',
        kind='integration_failed', text=_bounded_utf8(text, _MAX_NARRATIVE_BYTES),
        work_id=work_id,
    )


def record_integration_success(
    project_path: str,
    *,
    work_id: str,
    user_id: int,
) -> None:
    text = f'Integration completed for {work_id}; candidate updated.'
    _command(
        'project_brain.narrative.add', project_path,
        user_id=user_id,
        command_id=f'project-integration-complete:{work_id}',
        kind='integration_completed', text=text, work_id=work_id,
    )


def add_watch_item(
    project_path: str,
    *,
    kind: str,
    text: str,
    user_id: int,
    source_conversation_id: str = '',
) -> dict:
    item_id = 'pw_' + uuid.uuid4().hex[:20]
    item = _rb.invoke('conversations_ext', 'validate_watch_add',
        item_id=item_id, kind=str(kind or 'concern'), text=str(text or ''),
        source_conversation_id=str(source_conversation_id or ''), now_ms=int(time.time() * 1000),
    )
    _command(
        'project_brain.watch.add', project_path, user_id=user_id,
        command_id=f'project-watch-add:{item_id}', item=item,
    )
    return item


def update_watch_item(
    project_path: str,
    item_id: str,
    *,
    user_id: int,
    text: str | None = None,
    status: str | None = None,
    latest_result: dict | None = None,
) -> dict:
    current = next((item for item in watch_projection(
        project_path, user_id=user_id)['items'] if item.get('id') == item_id), None)
    item = _rb.invoke('conversations_ext', 'validate_watch_update',
        current=current, text=str(text) if text is not None else None, status=status,
        latest_result=dict(latest_result) if latest_result is not None else None,
        now_ms=int(time.time() * 1000),
    )
    _command(
        'project_brain.watch.update', project_path, user_id=user_id,
        command_id=f'project-watch-update:{item_id}:{uuid.uuid4().hex}', item=item,
    )
    return item


def delete_watch_item(project_path: str, item_id: str, *, user_id: int) -> None:
    _command(
        'project_brain.watch.delete', project_path, user_id=user_id,
        command_id=f'project-watch-delete:{item_id}', item_id=item_id,
    )


__all__ = [
    'WORK_TERMINAL_STATUSES', 'add_narrative', 'add_watch_item',
    'board_projection', 'charter_projection',
    'checker_catalog', 'confirm_project_context_delivery',
    'delete_watch_item', 'deterministic_work_id', 'ensure_work_item',
    'feed_projection', 'note_file_signal', 'note_isolated_workspace_signal',
    'note_todo_signal', 'prepare_project_context', 'promote_decision',
    'queue_radar_notices',
    'read_projection',
    'record_integration_failure', 'record_integration_success',
    'register_checker',
    'run_all_enabled_checkers', 'run_checker',
    'run_matching_checkers', 'settle_work_item', 'status_projection',
    'update_watch_item', 'watch_projection',
]
