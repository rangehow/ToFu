"""lib/tasks_pkg/handlers/paper_build.py — Agent-facing paper build tool.

The model edits .tex/.bib sources with the project tools, then verifies them
through the SAME bounded build service the browser preview uses: frozen
snapshots, supervised latexmk, validated PDFs and immutable receipts. This
handler only resolves the owned document, admits one build and formats the
verified receipt — it never spawns a compiler subprocess itself.
"""

from __future__ import annotations

import time
import uuid

from lib.log import get_logger
from lib.paper.builds.contract import validate
from lib.paper.builds.errors import BuildError
from lib.paper.builds.runtime import get_scheduler
from lib.paper.builds.service import start_preview
from lib.agent_core.storage_errors import StorageError
from lib.tasks_pkg.executor import _build_simple_meta, _finalize_tool_round
from lib.tasks_pkg.executor import tool_registry
from lib.tasks_pkg.manager._registry import task_user_id
from lib.tasks_pkg.segments import _rust_bridge
from lib.tools.paper_build import PAPER_BUILD_TOOL_NAMES

logger = get_logger(__name__)

_WAIT_DEADLINE_SECONDS = 220
_RENEW_INTERVAL_SECONDS = 45
_LISTED_DIAGNOSTICS = 16
_LOG_TAIL_CHARS = 1500


def _conv_id(task, cfg):
    return str(task.get('convId') or task.get('conv_id')
               or (cfg or {}).get('conv_id') or '')


def _resolve_document(conv_id: str, owner_user_id: int, path: str):
    """Return (document, error_text); exactly one owned document or a verdict."""
    from lib.paper.builds.documents import discover_documents
    payload = {'conv_id': conv_id}
    if path:
        payload['path'] = path
    result = discover_documents(payload, owner_user_id=owner_user_id)
    res = _rust_bridge.call(
        'handlers.paper_resolve_document_match',
        {
            'documents': result['documents'],
            'selected': result.get('selected'),
            'path': path,
        },
        sanitize=True,
    )
    return res.get('document'), res.get('error')


def _turn_aborted(task) -> bool:
    if task.get('aborted'):
        return True
    event = task.get('abort_event')
    return bool(event is not None and getattr(event, 'is_set', lambda: False)())


def _await_build(accepted: dict, task, owner_user_id: int):
    """Wait for one admitted build; returns (row, terminal_status)."""
    scheduler = get_scheduler()
    runtime = scheduler.production.runtime
    task_id = accepted['task_id']
    subscriber_id = accepted['subscriber_id']
    deadline = time.monotonic() + _WAIT_DEADLINE_SECONDS
    renew_at = time.monotonic() + _RENEW_INTERVAL_SECONDS
    while time.monotonic() < deadline:
        if _turn_aborted(task):
            _detach(scheduler, task_id, subscriber_id, owner_user_id)
            return None, 'aborted'
        row = runtime.get_owned(task_id, user_id=owner_user_id)
        status = (row or {}).get('status')
        if status in ('done', 'error', 'aborted'):
            return row, status
        if time.monotonic() >= renew_at:
            try:
                scheduler.renew(task_id, owner_user_id=owner_user_id,
                                subscriber_id=subscriber_id)
            except BuildError:
                pass
            renew_at = time.monotonic() + _RENEW_INTERVAL_SECONDS
        time.sleep(0.4)
    _detach(scheduler, task_id, subscriber_id, owner_user_id)
    return None, 'timeout'


def _detach(scheduler, task_id, subscriber_id, owner_user_id):
    try:
        scheduler.detach(task_id, owner_user_id=owner_user_id,
                         subscriber_id=subscriber_id)
    except BuildError:
        pass


def _fmt_diagnostics(diagnostics: list[dict]) -> str:
    return str(
        _rust_bridge.call(
            'handlers.paper_fmt_diagnostics',
            {'diagnostics': list(diagnostics or ())},
            sanitize=True,
        )
    )


def _log_tail(owner_user_id: int, document_id: str, build_id: str) -> str:
    try:
        scheduler = get_scheduler()
        with scheduler.cache.open_artifact(owner_user_id, document_id,
                                           build_id, 'build.log') as artifact:
            stream, size = artifact
            if size > _LOG_TAIL_CHARS:
                stream.seek(size - _LOG_TAIL_CHARS)
            data = stream.read(_LOG_TAIL_CHARS)
        return data.decode('utf-8', errors='replace')
    except (BuildError, OSError, ValueError):
        return ''


def _page_count(owner_user_id: int, document_id: str, build_id: str) -> int:
    """Page count from the build's own SyncTeX (never a recompile)."""
    try:
        scheduler = get_scheduler()
        with scheduler.cache.open_artifact(owner_user_id, document_id,
                                           build_id, 'document.synctex.gz') as artifact:
            stream, _size = artifact
            from lib.paper.latex_layout import parse_synctex
            from lib.paper.builds.synctex import _decoded_lines
            return int(parse_synctex(_decoded_lines(stream)).get('max_page') or 0)
    except Exception as _e:
        logger.debug('count pdf pages failed: %s', _e)
        # Page count is advisory garnish on the verdict; a cache/parse quirk
        # must never fail a compile report the agent depends on.
        return 0


def _receipt_verdict(receipt: dict, *, log_tail: bool) -> str:
    status = receipt['status']
    tail = (
        _log_tail(receipt['owner_user_id'], receipt['document_id'], receipt['build_id'])
        if status == 'failed' and log_tail
        else None
    )
    pages = (
        _page_count(receipt['owner_user_id'], receipt['document_id'], receipt['build_id'])
        if status == 'success'
        else 0
    )
    return str(
        _rust_bridge.call(
            'handlers.paper_receipt_verdict',
            {'receipt': receipt, 'log_tail': tail or None, 'pages': pages},
            sanitize=True,
        )
    )


def _latest_receipt(document: dict, owner_user_id: int):
    """Return (projection, receipt) of the latest retained build, if any."""
    from lib.paper.builds.document_repository import PaperDocumentRepository
    document_id = document.get('document_id')
    if not document_id:
        resolved = PaperDocumentRepository(owner_user_id).resolve([document])
        document_id = (resolved or [None])[0]
    if not document_id:
        return None, None
    projection = PaperDocumentRepository(owner_user_id).get(document_id)
    if not projection or not projection.get('receipt'):
        return projection, None
    return projection, projection['receipt']


def _latest_verdict(document: dict, owner_user_id: int) -> str:
    projection, receipt = _latest_receipt(document, owner_user_id)
    if not receipt:
        return ('该文档还没有已保留的构建结果（状态 %s）。'
                '请用 action=compile 触发一次编译。'
                % ((projection or {}).get('status') or 'unknown'))
    return ('最近一次已保留构建（build_id %s）：\n%s'
            % (receipt['build_id'][:12], _receipt_verdict(receipt, log_tail=False)))


def _layout_verdict(document: dict, owner_user_id: int) -> str:
    from lib.paper.builds.layout import document_layout
    projection, receipt = _latest_receipt(document, owner_user_id)
    if not receipt or receipt.get('status') != 'success':
        return '还没有成功构建可分析；请先调用 paper_build 编译一次。'
    report = document_layout(
        projection or {'document_id': document.get('document_id'), 'source': document},
        receipt['build_id'], owner_user_id=owner_user_id)
    return str(
        _rust_bridge.call('handlers.paper_layout_verdict', {'report': report}, sanitize=True)
    )


def _import_verdict(conv_id: str, arxiv: str, owner_user_id: int) -> str:
    from lib.paper.builds.imports import import_arxiv_source
    result = import_arxiv_source({'conv_id': conv_id, 'arxiv': arxiv},
                                 owner_user_id=owner_user_id)
    return str(
        _rust_bridge.call('handlers.paper_import_verdict', {'result': result}, sanitize=True)
    )


def _error_text(exc) -> str:
    return str(
        _rust_bridge.call(
            'handlers.paper_error_text',
            {
                'domain': 'build',
                'is_storage': isinstance(exc, StorageError),
                'code': str(getattr(exc, 'code', '') or ''),
                'message': str(exc),
            },
            sanitize=True,
        )
    )


@tool_registry.tool_set(
    PAPER_BUILD_TOOL_NAMES,
    category='project',
    description='Compile the conversation LaTeX paper and read verified diagnostics')
def _handle_paper_build_tool(task, tc, fn_name, tc_id, fn_args, rn,
                             round_entry, cfg, project_path, project_enabled,
                             all_tools=None):
    owner_user_id = task_user_id(task)
    conv_id = _conv_id(task, cfg)
    status = 'done'
    if not conv_id:
        content = '%s 需要一个会话上下文；当前调用没有会话标识。' % fn_name
    else:
        try:
            if fn_name == 'paper_import_arxiv':
                arxiv = str(fn_args.get('arxiv') or '').strip()
                content = (_import_verdict(conv_id, arxiv, owner_user_id) if arxiv
                           else '请提供 arXiv ID 或链接（arxiv 参数）。')
                if not arxiv:
                    status = 'error'
                _finalize_tool_round(task, rn, round_entry, [
                    _build_simple_meta(fn_name, content, source='PaperBuild',
                                       title=arxiv or 'arXiv 导入',
                                       snippet=content.split('\n', 1)[0][:160])],
                                     status=status)
                return tc_id, content, False
            document, problem = _resolve_document(
                conv_id, owner_user_id, str(fn_args.get('path') or '').strip())
            if problem:
                content = problem
                status = 'error'
            elif fn_name == 'paper_layout':
                content = _layout_verdict(document, owner_user_id)
            elif (fn_args.get('action') or 'compile') == 'diagnostics':
                content = _latest_verdict(document, owner_user_id)
            else:
                payload = validate({
                    'source': 'local', 'conv_id': conv_id,
                    'path': document.get('path') or document.get('main_file'),
                    'project_root': document.get('project_root') or '',
                    'main_file': document.get('main_file') or '',
                    'engine': fn_args.get('engine') or 'auto',
                    'request_id': uuid.uuid4().hex,
                    'subscriber_id': ('agent:%s' % (task.get('id') or uuid.uuid4().hex))[:160],
                }, 'PaperBuildRequestV1')
                accepted = start_preview(payload, owner_user_id=owner_user_id)
                row, terminal = _await_build(accepted, task, owner_user_id)
                receipt = ((row or {}).get('result') or {}).get('receipt')
                if receipt:
                    content = _receipt_verdict(receipt, log_tail=True)
                    status = 'done' if receipt['status'] == 'success' else 'error'
                elif terminal == 'timeout':
                    content = ('构建在 %d 秒内未完成（队列或编译超时）。'
                               '可稍后用 action=diagnostics 查询，或重新调用 compile。'
                               % _WAIT_DEADLINE_SECONDS)
                    status = 'error'
                elif terminal == 'aborted':
                    content = '本次构建随会话中断而取消；如需验证请重新调用 paper_build。'
                else:
                    error = ((row or {}).get('error') or {})
                    content = '构建未产生结果：%s' % (error.get('message') or terminal)
                    status = 'error'
        except (BuildError, StorageError) as exc:
            content = _error_text(exc)
            status = 'error'
        except Exception:
            logger.exception('[paper_build] unexpected failure')
            content = 'paper_build 内部错误；构建服务状态未受影响，可重试。'
            status = 'error'
    badge = ''
    if fn_name == 'paper_build':
        headline = content.split('\n', 1)[0]
        badge = ('✓ 编译成功' if status == 'done' and '成功' in headline
                 else ('✗ 编译失败' if status == 'error' else ''))
    meta = _build_simple_meta(
        fn_name, content, source='PaperBuild',
        title=str(fn_args.get('path')
                  or ('论文版面' if fn_name == 'paper_layout' else '论文构建')),
        snippet=content.split('\n', 1)[0][:160], badge=badge)
    if status != 'done':
        meta['writeOk'] = False
    _finalize_tool_round(task, rn, round_entry, [meta], status=status)
    return tc_id, content, False
