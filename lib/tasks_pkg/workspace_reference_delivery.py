"""Promote references to this task's verified file outputs, never arbitrary paths."""
from __future__ import annotations

from lib.log import get_logger
from lib.tasks_pkg import _core_rust_bridge as _bridge

logger = get_logger(__name__)


def _candidates(content, extensions):
    from markdown_it import MarkdownIt
    tokens = MarkdownIt('commonmark').parse(content + '\n\n```tofu-ui\n```\n')
    fence_line = content.replace('\r\n', '\n').replace('\r', '\n').count('\n') + 2
    tail = tokens[-1]
    if (tail.type != 'fence' or tail.level != 0 or tail.info != 'tofu-ui'
            or tail.map != [fence_line, fence_line + 2]):
        return {}
    hrefs = [
        child.attrGet('href') or ''
        for token in tokens[:-1]
        for child in (token.children or ())
        if child.type == 'link_open'
    ]
    paths = _bridge.call('lifecycle_and_delivery.workspace_ref_filter_links', {
        'hrefs': hrefs, 'extensions': list(extensions),
    })
    return dict.fromkeys(paths, None)


def append_workspace_output_links(task, *, finish_reason):
    """Supplement final presentation; failures never change the answer verdict."""
    cfg = task.get('config') or {}
    content = task.get('content') or ''
    if (finish_reason not in ('stop', 'end_turn') or not task.get('_attemptId')
            or not task.get('convId') or not task.get('id') or task.get('error')
            or task.get('aborted') or task.get('_transientRuntime')
            or task.get('_parentTaskId') or task.get('_flow_managed') or task.get('_vu_subtask')
            or task.get('_invocationEventSink') or cfg.get('planMode') is True
            or '[' not in content):
        return
    try:
        import lib
        from lib.desktop.remote import remote_worktree_binding
        if not getattr(lib, 'ARTIFACTS_ENABLED', True) or remote_worktree_binding(cfg):
            return
        policy = task.get('_workspaceRootPolicy') or {}
        root = policy.get('primaryPath')
        if not root or not any(row.get('path') == root and row.get('access') == 'rw'
                               for row in policy.get('roots', {}).values()):
            return
        from lib.artifacts.response_files import contract, publish_file
        from lib.project_mod.modifications import task_output_fingerprints
        from lib.tasks_pkg.manager._registry import task_user_id
        paths = _candidates(content, contract()['x-policy']['extensions'])
        if not paths:
            return
        fingerprints = task_output_fingerprints(root, task['id'], task['convId'], paths)
        owner = task_user_id(task)
        receipts = []
        abort_event = task.get('abort_event')
        def cancelled():
            return bool(task.get('aborted') or (abort_event and abort_event.is_set()))
        for path, fingerprint in fingerprints.items():
            if cancelled():
                return
            try:
                receipts.append(publish_file(
                    path, conv_id=task['convId'], user_id=owner,
                    roots=[root], task_id=task['id'], cancelled=cancelled,
                    expected_output_digest=fingerprint))
            except (OSError, ValueError):
                continue
        if receipts and not cancelled():
            fence = _bridge.call('lifecycle_and_delivery.workspace_ref_build_ui_fence', {
                'receipts': [{'id': r['id'], 'filename': r['filename']} for r in receipts],
            })
            if fence and task.get('content') == content:
                task['content'] = content + fence
    except Exception as error:
        logger.debug('Workspace output delivery unavailable: %s', type(error).__name__)
