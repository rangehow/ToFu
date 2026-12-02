"""lib/tasks_pkg/handlers/paper_citations.py — Agent-facing citation tools.

Track C (manubot model): citations are searched in real literature
(OpenAlex), fetched by persistent identifier (Crossref/OpenAlex) and inserted
through the journaled project write tools, so a hallucinated reference cannot
enter the manuscript. This handler only resolves the owned document (the SAME
``_resolve_document`` the build handler uses), drives
``lib/paper/citations`` and formats Chinese verdicts — it never performs
network I/O or file mutation itself.
"""

from __future__ import annotations

from lib.log import get_logger
from lib.paper import citations
from lib.paper.builds.errors import BuildError
from lib.agent_core.storage_errors import StorageError
from lib.tasks_pkg.executor import _build_simple_meta, _finalize_tool_round
from lib.tasks_pkg.executor import tool_registry
from lib.tasks_pkg.handlers.paper_build import _conv_id, _resolve_document
from lib.tasks_pkg.manager._registry import task_user_id
from lib.tasks_pkg.segments import _rust_bridge
from lib.tools.paper_citations import PAPER_CITATION_TOOL_NAMES

logger = get_logger(__name__)


def _error_text(exc) -> str:
    return str(
        _rust_bridge.call(
            'handlers.paper_error_text',
            {
                'domain': 'citations',
                'is_storage': isinstance(exc, StorageError),
                'code': str(getattr(exc, 'code', '') or ''),
                'message': str(exc),
            },
            sanitize=True,
        )
    )


def _search_verdict(fn_args) -> tuple[str, str]:
    query = str(fn_args.get('query') or '').strip()
    if not query:
        return '请提供检索关键词（query 参数），例如论文标题或作者+主题。', 'error'
    works = citations.search_works(query, limit=fn_args.get('limit') or 8)
    content = str(
        _rust_bridge.call(
            'handlers.paper_citations_format_search',
            {'works': list(works or ())},
            sanitize=True,
        )
    )
    return content, 'done'


def _insert_verdict(base: str, main_file: str, fn_args, task,
                    conv_id: str) -> tuple[str, str]:
    identifier = (str(fn_args.get('doi') or '').strip()
                  or str(fn_args.get('openalex_id') or '').strip()
                  or str(fn_args.get('arxiv') or '').strip())
    if not identifier:
        return ('请提供文献标识符：doi、openalex_id 或 arxiv 之一'
                '（先调用 paper_cite_search 获取真实 DOI）。'), 'error'
    bibtex, proposed_key = citations.fetch_bibtex(identifier)
    key = citations.validate_key(fn_args.get('key') or proposed_key)
    if key != proposed_key:
        bibtex = citations.rewrite_bibtex_key(bibtex, key)
    bib_rel = (str(fn_args.get('cite_file') or '').strip()
               or citations.default_bib_path(base, main_file))
    task_id = task.get('id')
    appended = citations.append_bib_entries(
        base, bib_rel, [(bibtex, key)], conv_id=conv_id, task_id=task_id)
    lines = []
    if appended['added']:
        lines.append('已将真实文献条目追加到 `%s`%s（键 `%s`，可撤销）。'
                     % (bib_rel, '（新建）' if appended['created'] else '', key))
    else:
        lines.append('条目已存在于 `%s`（键 `%s`），按去重跳过。' % (bib_rel, key))
    anchor = str(fn_args.get('anchor') or '')
    if anchor:
        tex_rel = (str(fn_args.get('tex_file') or '').strip() or main_file)
        if not tex_rel:
            return ('无法确定插入目标 .tex 文件：该文档没有主文件，'
                    '请用 tex_file 参数指定。'), 'error'
        inserted = citations.insert_cite(
            base, tex_rel, anchor, key,
            position=str(fn_args.get('anchor_position') or 'after'),
            conv_id=conv_id, task_id=task_id)
        if inserted['inserted']:
            lines.append('已在 `%s` 锚点后插入 \\cite{%s}（可撤销）。'
                         % (tex_rel, key))
        else:
            lines.append('`%s` 锚点处已存在 \\cite{%s}，无需重复插入。'
                         % (tex_rel, key))
    status = citations.bibliography_status(base, bib_rel)
    if not status['referenced']:
        stem = bib_rel[:-4] if bib_rel.lower().endswith('.bib') else bib_rel
        lines.append(
            '注意：未在任何 .tex 源中发现引用该文献库的 \\bibliography{%s} 或 '
            '\\addbibresource{%s}；请添加其一（并确认已加载 '
            'natbib/biblatex），否则参考文献不会输出。'
            % (stem, bib_rel.rsplit('/', 1)[-1]))
    lines.append('完成后请调用 paper_build 复验编译（undefined citation 会在'
                 '诊断中报告）；投稿前建议运行 paper_citation_audit。')
    return '\n'.join(lines), 'done'


def _audit_verdict(base: str, main_file: str, *, cursor: str = '') -> tuple[str, str]:
    report = citations.audit_document(base, main_file=main_file, cursor=cursor)
    res = _rust_bridge.call(
        'handlers.paper_citations_format_audit', {'report': report}, sanitize=True
    )
    return str(res['content']), str(res['status'])


@tool_registry.tool_set(
    PAPER_CITATION_TOOL_NAMES,
    category='project',
    description='Search, insert and verify real literature citations')
def _handle_paper_citations_tool(task, tc, fn_name, tc_id, fn_args, rn,
                                 round_entry, cfg, project_path,
                                 project_enabled, all_tools=None):
    owner_user_id = task_user_id(task)
    conv_id = _conv_id(task, cfg)
    status = 'done'
    if not conv_id:
        content = '%s 需要一个会话上下文；当前调用没有会话标识。' % fn_name
        status = 'error'
    else:
        try:
            if fn_name == 'paper_cite_search':
                content, status = _search_verdict(fn_args)
            else:
                document, problem = _resolve_document(
                    conv_id, owner_user_id,
                    str(fn_args.get('path') or '').strip())
                if problem:
                    content, status = problem, 'error'
                else:
                    base = str(document.get('project_root') or '')
                    main_file = str(document.get('main_file')
                                    or document.get('path') or '')
                    if not base:
                        content = ('该论文文档没有本地项目根目录，无法读写引用'
                                   '文件；请先挂载包含 TeX 项目的目录。')
                        status = 'error'
                    elif fn_name == 'paper_cite_insert':
                        content, status = _insert_verdict(
                            base, main_file, fn_args, task, conv_id)
                    else:
                        content, status = _audit_verdict(base, main_file, cursor=fn_args.get('cursor', ''))
        except (BuildError, StorageError) as exc:
            content = _error_text(exc)
            status = 'error'
        except Exception:
            logger.exception('[paper_citations] unexpected failure')
            content = ('引用工具内部错误；项目文件未被修改（已发生的写入均可'
                       '通过撤销回滚），可重试。')
            status = 'error'
    title = {'paper_cite_search': '文献检索',
             'paper_cite_insert': '插入引用',
             'paper_citation_audit': '引用审计'}.get(fn_name, fn_name)
    meta = _build_simple_meta(
        fn_name, content, source='PaperCitations', title=title,
        snippet=content.split('\n', 1)[0][:160])
    if status != 'done':
        meta['writeOk'] = False
    _finalize_tool_round(task, rn, round_entry, [meta], status=status)
    return tc_id, content, False
