"""Handlers for owner-scoped range/search access to large tool results.

Single-call arguments remain wire-compatible. Native ``reads`` / ``searches``
batches execute through the shared concurrent runner, isolate per-item failures,
and return input-ordered results under one aggregate model-view token budget.
Canonical query JSON and decoded program values retain the complete page.
"""

from __future__ import annotations

import json

from lib.log import get_logger
from lib.llm.llm_errors import AbortedError
from lib.agent_core.storage_errors import StorageError, TRANSIENT_STORAGE_CODES
from lib.media_attachments import attachment_source_url
from lib.tasks_pkg.executor import _build_simple_meta, _finalize_tool_round
from lib.tasks_pkg.executor import tool_registry
from lib.tasks_pkg.handlers._adapter import run_batch_concurrent
from lib.tasks_pkg.handlers._artifact_page_budget import plan_source_limit
from lib.tasks_pkg.manager import task_user_id
from lib.tasks_pkg.segments import _rust_bridge
from lib.tasks_pkg.tool_runtime import active_context_for_call
from lib.project_mod.tool_admission import Cancellation
from lib.tool_results.tool_result_artifacts import (
    ToolResultArtifactRepository, resolve_artifact_ref)
from lib.tools.contracts import ToolContractError
from lib.tools.tool_result_artifacts import (
    TOOL_RESULT_ARTIFACT_CONTRACTS,
    TOOL_RESULT_ARTIFACT_NAMES,
    artifact_failure_envelope,
)


_CONTRACTS = {contract.name: contract
              for contract in TOOL_RESULT_ARTIFACT_CONTRACTS}
logger = get_logger(__name__)

#: Bound on media descriptors replayed from one read (model blocks + tiles).
_MAX_MEDIA_REPLAY = 8

_MEDIA_REF_PREFIX = 'tofu-media:'

_MIME_EXTENSIONS = {
    'image/jpeg': 'jpeg', 'image/png': 'png', 'image/gif': 'gif',
    'image/webp': 'webp', 'image/svg+xml': 'svg',
}


def _media_descriptors_of(read_result):
    """``(tofu-media ref, mime)`` pairs carried by one successful read."""
    if not isinstance(read_result, dict):
        return []
    pairs = _rust_bridge.call(
        'handlers.media_descriptors_of', {'read_result': read_result}, sanitize=True
    )
    return [(item[0], item[1]) for item in pairs]


def _mime_ext(mime):
    return str(
        _rust_bridge.call('handlers.mime_ext', {'mime': str(mime or '')}, sanitize=True)
    )

#: Stay inside ``budget_tool_result_v2``'s pass-through band. Otherwise a
#: continuation response can itself spill into another artifact pointer.
from lib.tool_results.tool_result_query_contract import CONTRACT, SIGNED_CURSOR_PREFIXES
from lib.tools.result_surfaces_generated import CONTRACT as _RESULT_SURFACES
_RESPONSE_TOKEN_BUDGET = CONTRACT['response']['tokens']
_MAX_BATCH_WORKERS = 4
_BATCH_KEYS = {name: _RESULT_SURFACES['batchFailureArguments'][name]
               for name in TOOL_RESULT_ARTIFACT_NAMES}


def _count_tokens(text: str, model: str) -> int:
    try:
        from lib.token_counter import count_text
        return max(0, int(count_text(text, model=model or '')))
    except Exception as exc:
        logger.debug('[ToolArtifact] token counter fallback: %s', exc)
        return len(text.encode('utf-8')) if text else 0


def _serialize(result: dict) -> str:
    return json.dumps(result, ensure_ascii=False, sort_keys=True,
                      separators=(",", ":"))


def _model_tokens(fn_name: str, result: dict, model: str) -> int:
    """Use the common delivery projection; returned/captured JSON stays exact."""
    from lib.tools.result_surfaces import project_model_source
    text = _serialize(result)
    failure = artifact_failure_envelope(fn_name, result, text)
    view = failure.to_model_text() if failure is not None else project_model_source(fn_name, text)
    return _count_tokens(view, model)


def _metadata_refusal(result=None):
    return dict(
        _rust_bridge.call(
            'handlers.metadata_refusal', {'result': result}, sanitize=True
        )
    )


def _fit_read_result(result, model, token_budget, *, measured_tokens=None):
    # Opaque cursors cannot be reconstructed after trimming text locally.
    if (measured_tokens if measured_tokens is not None else
            _model_tokens('read_tool_artifact', result, model)) <= token_budget:
        return result
    if result.get('resumeCursor') or str(result.get('nextCursor', '')).startswith(SIGNED_CURSOR_PREFIXES):
        return _metadata_refusal(result)
    visible = result.get('content') or ''
    low, high, best = 1, len(visible), None
    while low <= high:
        mid = (low + high) // 2
        prefix = visible[:mid]
        candidate = {**result, 'content': prefix, 'nextCursor': str(int(result.get('offset', 0)) + len(prefix.encode())), 'truncated': True, 'outputTruncated': True}
        if _model_tokens('read_tool_artifact', candidate, model) <= token_budget:
            best, low = candidate, mid + 1
        else:
            high = mid - 1
    return best if best is not None else _metadata_refusal(result)


def _fit_search_result(result, model, token_budget, *, measured_tokens=None):
    if (measured_tokens if measured_tokens is not None else
            _model_tokens('search_tool_artifact', result, model)) <= token_budget:
        return result
    return _metadata_refusal(result)


def _fit_one_result(fn_name, result, model, token_budget, *, measured_tokens=None):
    if fn_name == 'read_tool_artifact':
        return _fit_read_result(result, model, token_budget, measured_tokens=measured_tokens)
    return _fit_search_result(result, model, token_budget, measured_tokens=measured_tokens)


def _check_cancellation(abort):
    if abort is not None and abort():
        raise AbortedError('Artifact query cancelled by its owner')


def _fit_batch_to_budget(fn_name, results, model, *, refit=None, abort=None):
    _check_cancellation(abort)
    wrapper = {'status': 'ok' if all(x.get('status') == 'ok' for x in results) else 'partial_failure', 'items': results}
    total = _model_tokens(fn_name, wrapper, model)
    if total > _RESPONSE_TOKEN_BUDGET:
        demands = [_model_tokens(fn_name, item, model) for item in results]
        plan = _rust_bridge.call(
            'handlers.allocate_batch_token_budgets',
            {
                'results': [{'status': item.get('status')} for item in results],
                'demands': demands,
                'total': total,
                'response_token_budget': _RESPONSE_TOKEN_BUDGET,
            },
            sanitize=True,
        )
        requests = [
            (int(entry['index']), int(entry['budget']), results[int(entry['index'])])
            for entry in plan
        ]
        if refit is None:
            replacements = [_fit_one_result(fn_name, item, model, share)
                            for _, share, item in requests]
        else:
            replacements = run_batch_concurrent(
                requests, lambda request: refit(*request),
                max_workers=_MAX_BATCH_WORKERS, tag='ToolArtifactFit', abort=abort)
        _check_cancellation(abort)
        fitted = list(results)
        for (index, _, item), replacement in zip(requests, replacements):
            fitted[index] = replacement if replacement is not None else {
                **{key: item[key] for key in ('index', 'artifactRef', 'query') if key in item},
                'status': 'error',
                'error': {'code': 'artifact_store_unavailable', 'retryable': True}}
        wrapper = {**wrapper, 'items': fitted, 'status': 'ok' if all(x.get('status') == 'ok' for x in fitted) else 'partial_failure'}
        if _model_tokens(fn_name, wrapper, model) > _RESPONSE_TOKEN_BUDGET:
            return _serialize(_metadata_refusal())
    return _serialize(wrapper)


def _fit_source_result(fn_name, arguments, result, *, user_id, repository,
                       model, token_budget, task, abort=None):
    """Refit only through the original source cursor, using observed demand."""
    identity = {'index': result['index']} if 'index' in result else {}
    # One proposal plus one correction for changed cursor/metadata size;
    # remaining retries use the existing strictly halving source limit.
    planning_attempts = 2
    while result.get('status') == 'ok':
        _check_cancellation(abort)
        source_tokens = _model_tokens(fn_name, result, model)
        fitted = _fit_one_result(fn_name, result, model, token_budget,
                                 measured_tokens=source_tokens)
        if fitted.get('status') == 'ok':
            return fitted
        is_read = fn_name == 'read_tool_artifact'
        content = result.get('content') or ''
        if is_read and len(content) <= 1:
            return fitted
        extent = (len(content.encode('utf-8')) if is_read
                  else len(result.get('items') or []))
        source_limit = arguments.get('limit', 8192 if is_read else 8)
        smaller_limit = min(source_limit // 2, extent // 2)
        if smaller_limit < 1:
            return fitted
        if planning_attempts:
            planning_attempts -= 1
            planned = plan_source_limit(fn_name, result, token_budget, source_tokens,
                lambda page: _model_tokens(fn_name, page, model))
            if planned is not None:
                smaller_limit = min(source_limit - 1, planned)
        arguments = {**arguments, 'limit': smaller_limit}
        # A short EOF page must not be fetched unchanged at several limits.
        # Keep whole matches/codepoints and let storage sign the new cursor.
        result = {**_execute_one(
            fn_name, arguments, user_id=user_id, repository=repository,
            model=model, token_budget=None, task=task, abort=abort), **identity}
    return result


def _parse_cursor(arguments: dict) -> int | str:
    return _rust_bridge.call(
        'handlers.parse_cursor',
        {
            'cursor': arguments.get('cursor'),
            'signed_prefixes': list(SIGNED_CURSOR_PREFIXES),
            'invalid_next_action': CONTRACT['failures']['invalid_cursor']['nextAction'],
        },
        sanitize=True,
    )


def _error_result(exc: Exception) -> dict:
    if isinstance(exc, ToolContractError):
        return {"status": "error", "error": exc.to_dict()}
    is_storage = isinstance(exc, StorageError)
    if not is_storage or exc.code not in {
        f['storageCode'] for f in CONTRACT['failures'].values()
    }:
        logger.warning('[ToolArtifact] owner-scoped read failed: %s', exc, exc_info=True)
    return dict(
        _rust_bridge.call(
            'handlers.build_artifact_error_result',
            {
                'storage_code': exc.code if is_storage else None,
                'storage_transient': bool(
                    is_storage and exc.code in TRANSIENT_STORAGE_CODES
                ),
                'storage_retry_after_ms': (
                    exc.retry_after_ms if is_storage else None
                ),
                'contract_failures': CONTRACT['failures'],
            },
            sanitize=True,
        )
    )


def _execute_one(fn_name: str, arguments: dict, *, user_id: int,
                 repository: ToolResultArtifactRepository, model: str = '',
                 token_budget: int | None = _RESPONSE_TOKEN_BUDGET,
                 task=None, abort=None) -> dict:
    try:
        cursor = _parse_cursor(arguments)
        raw_ref = str(arguments.get('artifact_ref') or '')
        resolved_ref = resolve_artifact_ref(task, raw_ref, user_id=user_id)
        if resolved_ref is None:
            return {
                "status": "error",
                "artifactRef": raw_ref,
                "error": {
                    "code": "artifact_unavailable",
                    "coverage": "unavailable",
                    "retryable": False,
                    "nextAction": (
                        "Unknown or expired artifact reference. Quote the artifactRef exactly as returned; historical evidence is not recovered by repeating the source tool."),
                },
            }
        _check_cancellation(abort)
        if fn_name == 'read_tool_artifact':
            result = repository.read_range(
                user_id=user_id,
                artifact_ref=resolved_ref,
                offset=cursor,
                limit=arguments.get('limit', 8192),

                **({'selector': arguments['selector']} if 'selector' in arguments else {}),
            )
        else:
            result = repository.search(
                user_id=user_id,
                artifact_ref=resolved_ref,
                query=arguments['query'],
                cursor=cursor,
                limit=arguments.get('limit', 8),
            )
        if result is None:
            return {
                "status": "error",
                "artifactRef": arguments.get('artifact_ref'),
                "error": {
                    "code": "artifact_unavailable",

                    "coverage": "unavailable",
                    "retryable": False,
                    "nextAction": (
                        "Historical evidence is unavailable. A separately authorized source call is a new observation, not recovery."),
                },
            }
        result = {"status": "ok", **result}
        if resolved_ref != raw_ref:
            # Echo the model's own handle so follow-up ranges keep quoting
            # the alias; nested child refs stay canonical digests.
            result['artifactRef'] = raw_ref
        if token_budget is None:
            return result
        return _fit_source_result(
            fn_name, arguments, result, user_id=user_id, repository=repository,
            model=model, token_budget=token_budget, task=task, abort=abort)
    except Exception as exc:
        if isinstance(exc, AbortedError) and abort is not None and abort():
            raise
        failed = _error_result(exc)
        failed['artifactRef'] = arguments.get('artifact_ref')
        if fn_name == 'search_tool_artifact':
            failed['query'] = arguments.get('query')
        return failed


def _normalize_calls(fn_name: str, arguments: dict) -> tuple[list[dict], bool]:
    res = _rust_bridge.call(
        'handlers.normalize_artifact_calls',
        {
            'fn_name': fn_name,
            'arguments': arguments,
            'batch_key': _BATCH_KEYS[fn_name],
        },
        sanitize=True,
    )
    return list(res['calls']), bool(res['isBatch'])


@tool_registry.tool_set(
    TOOL_RESULT_ARTIFACT_NAMES,
    category="artifacts",
    description="Bounded continuation for large tool results",
)
def _handle_tool_result_artifact(task, tc, fn_name, tc_id, fn_args, rn,
                                 round_entry, cfg, project_path,
                                 project_enabled, all_tools=None):
    contract = _CONTRACTS[fn_name]
    raw_arguments = fn_args if isinstance(fn_args, dict) else {}
    model = task.get('model', '') if isinstance(task, dict) else ''
    context = active_context_for_call(task, round_num=rn, tool_call_id=tc_id,
                                      round_entry=round_entry)
    abort = Cancellation(task, context).is_set
    try:
        _check_cancellation(abort)
        arguments = contract.validate_arguments(fn_args)
        calls, is_batch = _normalize_calls(fn_name, arguments)
        owner = task_user_id(task)
        repository = ToolResultArtifactRepository()
        if is_batch:
            results = run_batch_concurrent(
                calls,
                lambda item: _execute_one(
                    fn_name, item, user_id=owner, repository=repository, model=model,
                    token_budget=_RESPONSE_TOKEN_BUDGET,
                    task=task, abort=abort),
                max_workers=_MAX_BATCH_WORKERS,
                tag='ToolArtifact',
                abort=abort,
            )
            _check_cancellation(abort)
            indexed = [{"index": index, **(result or {
                "status": "error",
                "error": {"code": "artifact_store_unavailable",
                          "retryable": True},
            })} for index, result in enumerate(results)]
            content = _fit_batch_to_budget(
                fn_name, indexed, model,
                refit=lambda index, budget, page: _fit_source_result(
                    fn_name, calls[index], page, user_id=owner,
                    repository=repository, model=model, token_budget=budget,
                    task=task, abort=abort), abort=abort)
            batch_result = json.loads(content)
            succeeded = batch_result['status'] == 'ok'
        else:
            result = _execute_one(
                fn_name, calls[0], user_id=owner, repository=repository,
                model=model, task=task, abort=abort)
            content = _serialize(_fit_one_result(
                fn_name, result, model, _RESPONSE_TOKEN_BUDGET))
            succeeded = result.get('status') == 'ok'
    except Exception as exc:
        if isinstance(exc, AbortedError) and abort():
            raise
        logger.debug('tool result artifact execution failed: %s', exc)
        result = _error_result(exc)
        content = _serialize(result)
        succeeded = False
        is_batch = False

    media_refs = []
    if fn_name == 'read_tool_artifact':
        if is_batch:
            for item in batch_result.get('items', []):
                if item.get('status') == 'ok':
                    media_refs.extend(_media_descriptors_of(item))
        elif succeeded:
            media_refs = _media_descriptors_of(result)
    media_capped = len(media_refs) > _MAX_MEDIA_REPLAY
    media_refs = media_refs[:_MAX_MEDIA_REPLAY]
    if media_refs:
        from lib.tools.result_value import (
            CapturedToolResult, ResultPart, TrustedResultText)
        coverage = 'partial' if media_capped else 'complete'
        parts = [ResultPart('json', content)]
        parts.extend(ResultPart('media', reference=ref, mime_type=mime)
                     for ref, mime in media_refs)
        content = TrustedResultText(
            content,
            canonical=CapturedToolResult(
                tuple(parts), retention_coverage=coverage))

    if not succeeded:
        from lib.tools.result_value import TrustedResultText, capture_result
        native_value = batch_result if is_batch else json.loads(content)
        failure = artifact_failure_envelope(fn_name, native_value, content)
        if failure is not None:
            # As with gateway failures, model policy and native decoded evidence
            # share one capture. No display wrapper becomes program input.
            content = TrustedResultText(failure.to_envelope_text(),
                canonical=capture_result(content, execution_status='error'), envelope=True)

    batch_key = _BATCH_KEYS[fn_name]
    batch_size = len(raw_arguments.get(batch_key) or [])
    title = (f'{batch_size} artifact operations' if batch_size
             else str(raw_arguments.get('artifact_ref') or '')[:96])
    meta = _build_simple_meta(
        fn_name, content, source='Tool Result Artifact', title=title,
        snippet=('bounded artifact results' if succeeded
                 else 'artifact read partially or fully failed'),
        badge=('' if succeeded else '❌ failed'),
    )
    if media_refs:
        meta['imageDataUris'] = [
            {'uri': attachment_source_url(ref[len(_MEDIA_REF_PREFIX):]),
             'format': _mime_ext(mime),
             'filename': f'artifact-media-{index + 1}.{_mime_ext(mime)}'}
            for index, (ref, mime) in enumerate(media_refs)]
    _finalize_tool_round(task, rn, round_entry, [meta],
                         status='done' if succeeded else 'error')
    return tc_id, content, False
