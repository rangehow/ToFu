"""MCP-specific tool-display helpers (Rust-backed)."""

import json as _policy_json
from pathlib import Path as _PolicyPath
import re as _re

from lib.log import get_logger
from lib.tasks_pkg.segments import _rust_bridge

logger = get_logger(__name__)

_MCP_RESOURCE_KEYS = (
    'file_path', 'path', 'file_name', 'name', 'title', 'issue_number', 'pull_number',
    'query', 'q', 'keyword', 'url', 'branch', 'doc', 'app_id', 'appid',
    'experiment_id_or_name_or_url', 'experiment_or_url', 'experiment_id',
    'base_id', 'experiment_id_or_name', 'job_id', 'job_ids', 'ids', 'run_id',
    'runid', 'session_id', 'pod_name', 'queue_name', 'queue', 'key',
    'template_id', 'space_id', 'memory_id',
)
_MCP_CONTAINER_KEYS = ('project_id', 'repo', 'cluster', 'namespace')
_MCP_SEG_MAX = 40
_MCP_MODIFIER_KEYS = ('method', 'regex', 'field', 'node_id', 'dry_run')
_MCP_MODIFIER_MAX = 2
_MCP_MODIFIER_SEG_MAX = 28
_KM_DOC_RE = _re.compile(r'/(?:collabpage|page)/(\d+)')

_LLM_CANVAS_POLICY = _policy_json.loads(
    (_PolicyPath(__file__).resolve().parents[3] / 'contracts' / 'llm_canvas_links_v1.json')
    .read_text(encoding='utf-8')
)
_LLM_CANVAS_BASE = _LLM_CANVAS_POLICY['origin'] + _LLM_CANVAS_POLICY['canvasPathPrefix']
_LLM_EXPERIMENT_KEYS = tuple(_LLM_CANVAS_POLICY['inputKeys'])


def _resolve_project_name(pid: str, *, user_id=None) -> str:
    try:
        from lib.mcp.project_names import get_project_name
        return get_project_name(pid, user_id=user_id) or ''
    except ImportError as e:
        logger.debug('[ToolDisplay] mcp.project_names unavailable: %s', e)
        return ''


def _resolve_doc_title(content_id: str, *, user_id=None) -> str:
    try:
        from lib.mcp.project_names import get_doc_title
        return get_doc_title(content_id, user_id=user_id) or ''
    except ImportError as e:
        logger.debug('[ToolDisplay] mcp.project_names get_doc_title unavailable: %s', e)
        return ''


def _lookup_project_name(pid: str, *, user_id=None) -> str | None:
    s = str(pid or '').strip()
    if len(s) == 24 and all(c in '0123456789abcdef' for c in s.lower()):
        name = _resolve_project_name(s, user_id=user_id)
        return name or None
    return None


def _lookup_doc_title(val, *, user_id=None) -> str | None:
    cid = _doc_cid(val)
    if cid:
        title = _resolve_doc_title(cid, user_id=user_id)
        return title or None
    return None


def _short_project_id(pid: str, *, user_id=None) -> str:
    s = str(pid).strip()
    cached = _lookup_project_name(s, user_id=user_id)
    return str(
        _rust_bridge.call(
            'tool_display.short_project_id',
            {'pid': s, 'cached_name': cached},
            sanitize=True,
        )
    )


def _doc_cid(val) -> str:
    return str(_rust_bridge.call('tool_display.doc_cid', {'val': val}, sanitize=True))


def _short_doc_id(val, *, user_id=None) -> str:
    cached = _lookup_doc_title(val, user_id=user_id) if val is not None else None
    return str(
        _rust_bridge.call(
            'tool_display.short_doc_id',
            {'val': val, 'cached_title': cached},
            sanitize=True,
        )
    )


def _short_job_id(val: str) -> str:
    return str(_rust_bridge.call('tool_display.short_job_id', {'val': str(val)}, sanitize=True))


def _render_mcp_arg(key: str, val, *, user_id=None) -> str:
    project_name = _lookup_project_name(val, user_id=user_id) if key == 'project_id' and val is not None else None
    doc_title = _lookup_doc_title(val, user_id=user_id) if key == 'doc' and val is not None else None
    return str(
        _rust_bridge.call(
            'tool_display.render_mcp_arg',
            {
                'key': key,
                'val': val,
                'project_name': project_name,
                'doc_title': doc_title,
            },
            sanitize=True,
        )
    )


def _render_modifier_chip(key: str, val) -> str:
    return str(
        _rust_bridge.call(
            'tool_display.render_modifier_chip',
            {'key': key, 'val': val},
            sanitize=True,
        )
    )


def _mcp_modifier_chips(fn_args, resource: str) -> list:
    if not isinstance(fn_args, dict):
        return []
    return list(
        _rust_bridge.call(
            'tool_display.mcp_modifier_chips',
            {'fn_args': fn_args, 'resource': resource},
            sanitize=True,
        )
    )


def _mcp_arg_suffix(fn_args, *, user_id=None):
    if not isinstance(fn_args, dict):
        return ''
    project_name = (
        _lookup_project_name(fn_args.get('project_id'), user_id=user_id)
        if fn_args.get('project_id') is not None
        else None
    )
    doc_title = (
        _lookup_doc_title(fn_args.get('doc'), user_id=user_id)
        if fn_args.get('doc') is not None
        else None
    )
    return str(
        _rust_bridge.call(
            'tool_display.mcp_arg_suffix',
            {
                'fn_args': fn_args,
                'project_name': project_name,
                'doc_title': doc_title,
            },
            sanitize=True,
        )
    )


def _mcp_links(fn_args, *, fn_name='', tool_content=None, user_id=None, tool_result_evidence=None):
    if not isinstance(fn_args, dict):
        return {}
    suffix, links = _llm_canvas_display(
        fn_name, fn_args, tool_content, tool_result_evidence=tool_result_evidence
    )
    if suffix is not None:
        return links
    try:
        pid = fn_args.get('project_id')
        if pid:
            label = _render_mcp_arg('project_id', pid, user_id=user_id)
            from lib.mcp.project_names import get_project_url
            href = get_project_url(str(pid).strip(), user_id=user_id)
            if label and href:
                links[label] = href
    except Exception as e:
        logger.debug('[ToolDisplay] overleaf link resolve failed: %s', e)
    try:
        doc = fn_args.get('doc')
        if doc:
            label = _render_mcp_arg('doc', doc, user_id=user_id)
            from lib.mcp.project_names import get_doc_url
            href = get_doc_url(_doc_cid(doc), user_id=user_id)
            if label and href:
                links[label] = href
    except Exception as e:
        logger.debug('[ToolDisplay] xuecheng link resolve failed: %s', e)
    return links


def _mcp_batch_paths(fn_args):
    if not isinstance(fn_args, dict):
        return []
    rows = _rust_bridge.call('tool_display.mcp_batch_paths', {'fn_args': fn_args}, sanitize=True)
    return [(p, bool(is_del)) for p, is_del in rows]


def _llm_experiment_id(value):
    return str(
        _rust_bridge.call(
            'tool_display.llm_experiment_id',
            {'value': value, 'policy': _LLM_CANVAS_POLICY},
            sanitize=True,
        )
    )


def _llm_complete_retained_evidence(evidence, *, retained_source=True):
    return bool(
        _rust_bridge.call(
            'tool_display.llm_complete_retained_evidence',
            {
                'evidence': evidence,
                'policy': _LLM_CANVAS_POLICY,
                'retained_source': retained_source,
            },
            sanitize=True,
        )
    )


def _llm_successful_result(value, *, tool_result_evidence=None):
    return dict(
        _rust_bridge.call(
            'tool_display.llm_successful_result',
            {
                'value': value,
                'tool_result_evidence': tool_result_evidence,
                'policy': _LLM_CANVAS_POLICY,
            },
            sanitize=True,
        )
    )


def _llm_canvas_display(fn_name, fn_args, tool_content=None, *, tool_result_evidence=None):
    res = _rust_bridge.call(
        'tool_display.llm_canvas_display',
        {
            'fn_name': fn_name,
            'fn_args': fn_args,
            'tool_content': tool_content,
            'tool_result_evidence': tool_result_evidence,
            'policy': _LLM_CANVAS_POLICY,
        },
        sanitize=True,
    )
    return res.get('label'), dict(res.get('meta') or {})


def compose_mcp_display(
    fn_name,
    fn_args,
    *,
    tool_content=None,
    user_id=None,
    tool_result_evidence=None,
):
    project_name = (
        _lookup_project_name(fn_args.get('project_id'), user_id=user_id)
        if isinstance(fn_args, dict) and fn_args.get('project_id') is not None
        else None
    )
    doc_title = (
        _lookup_doc_title(fn_args.get('doc'), user_id=user_id)
        if isinstance(fn_args, dict) and fn_args.get('doc') is not None
        else None
    )
    res = _rust_bridge.call(
        'tool_display.compose_mcp_display',
        {
            'fn_name': fn_name,
            'fn_args': fn_args,
            'tool_content': tool_content,
            'tool_result_evidence': tool_result_evidence,
            'project_name': project_name,
            'doc_title': doc_title,
            'policy': _LLM_CANVAS_POLICY,
        },
        sanitize=True,
    )
    return str(res.get('display') or ''), bool(res.get('matched'))
