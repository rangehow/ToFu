"""Managed local deployment tools (Rust-backed formatting)."""

from __future__ import annotations

from lib.local_serve import api as serve_api
from lib.local_serve.tool_defs import LOCAL_SERVE_TOOL_NAMES
from lib.log import get_logger
from lib.tasks_pkg.executor import _build_simple_meta, _finalize_tool_round, tool_registry
from lib.tasks_pkg.segments import _rust_bridge
from lib.tool_results.tool_rejection import stamp_tool_rejection

logger = get_logger(__name__)


def _fmt(kind: str, data: dict, **extra) -> str:
    return str(_rust_bridge.call('handlers.local_serve_format', {'kind': kind, 'data': data, **extra}, sanitize=True))


def _fmt_hardware(hw: dict) -> str:
    return _fmt('hardware', hw)


def _fmt_prepare(result: dict) -> str:
    return _fmt('prepare', result)


def _fmt_candidate(rank: int, cand: dict) -> str:
    return _fmt('candidate', cand, rank=rank)


def _fmt_recommend(result: dict) -> str:
    return _fmt('recommend', result)


def _fmt_instance(row: dict) -> str:
    return _fmt('instance', row)


def _fmt_status(result: dict) -> str:
    return _fmt('status', result)


def _outcome(action: str, **kwargs) -> tuple[str, str]:
    res = _rust_bridge.call('handlers.format_local_serve_outcome', {'action': action, **kwargs}, sanitize=True)
    return str(res['content']), str(res['status'])


def _rejected(round_entry, fn_name, content):
    stamp_tool_rejection(round_entry, {'kind': 'approval_receipt_missing', 'tool': fn_name}, reason=content, retryable=False)


@tool_registry.tool_set(
    LOCAL_SERVE_TOOL_NAMES,
    category='local_serve',
    description='Deploy and manage local model servers (vLLM/SGLang/Ollama/llama.cpp)')
def _handle_local_serve_tool(task, tc, fn_name, tc_id, fn_args, rn,
                             round_entry, cfg, project_path, project_enabled,
                             all_tools=None):
    from lib.tasks_pkg.tool_dispatch._approval import consume_approval_receipt
    from lib.tasks_pkg.manager._registry import task_user_id

    status = 'done'
    title = str(fn_args.get('model_path') or fn_args.get('instance_id') or '')
    owner_user_id = task_user_id(task)
    try:
        if fn_name == 'local_serve_recommend':
            content = _fmt_recommend(serve_api.recommend(fn_args.get('purpose') or None))
        elif fn_name == 'local_serve_prepare':
            content = _fmt_prepare(serve_api.prepare(
                str(fn_args.get('model_path') or ''), engine=fn_args.get('engine') or None))
        elif fn_name == 'local_serve_deploy':
            if not consume_approval_receipt(task, fn_name, tc_id, fn_args):
                content, status = _outcome('deploy_rejected')
                _rejected(round_entry, fn_name, content)
            else:
                created = serve_api.create_deployment(
                    str(fn_args.get('model_path') or ''),
                    owner_user_id=owner_user_id, engine=fn_args.get('engine') or None)
                if not created.get('ok'):
                    content, status = _outcome('deploy_create_failed', data=created)
                else:
                    instance_id = created['instance']['id']
                    kicked = serve_api.start_deployment_async(instance_id, owner_user_id=owner_user_id)
                    if not kicked.get('ok'):
                        content, status = _outcome('deploy_start_failed', data=kicked)
                    else:
                        content, status = _outcome('deploy_started', instance_id=instance_id)
        elif fn_name == 'local_serve_status':
            content = _fmt_status(serve_api.deployment_status(
                str(fn_args.get('instance_id') or ''), owner_user_id=owner_user_id))
        elif fn_name == 'local_serve_list':
            rows = serve_api.list_deployments(owner_user_id=owner_user_id).get('instances') or []
            content, status = _outcome('list', formatted_rows=[_fmt_instance(r) for r in rows])
        elif fn_name == 'local_serve_stop':
            iid = str(fn_args.get('instance_id') or '')
            content, status = _outcome('stop', instance_id=iid,
                                       data=serve_api.stop_deployment(iid, owner_user_id=owner_user_id))
        elif fn_name == 'local_serve_remove':
            if not consume_approval_receipt(task, fn_name, tc_id, fn_args):
                content, status = _outcome('remove_rejected')
                _rejected(round_entry, fn_name, content)
            else:
                iid = str(fn_args.get('instance_id') or '')
                content, status = _outcome('remove', instance_id=iid,
                                           data=serve_api.remove_deployment(iid, owner_user_id=owner_user_id))
        else:
            content, status = _outcome('unknown', fn_name=fn_name)
    except Exception as exc:
        logger.warning('[LocalServe] %s failed: %s', fn_name, exc, exc_info=True)
        content, status = '本地部署操作失败：%s' % exc, 'error'

    ok = bool(_rust_bridge.call('handlers.local_serve_content_is_ok', {'status': status, 'content': content}, sanitize=True))
    meta = _build_simple_meta(
        fn_name, content, source='LocalServe', title=title,
        snippet=content.split('\n', 1)[0][:160], badge='🖥️ ready' if ok else '❌ blocked')
    if status != 'done':
        meta['writeOk'] = False
    _finalize_tool_round(task, rn, round_entry, [meta], status=status)
    return tc_id, content, False
