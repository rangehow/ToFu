"""Pipeline entry point + post-compact context re-injection (Rust-backed)."""

from contextlib import nullcontext
import time

from lib.log import audit_log, get_logger
from lib.tasks_pkg.compaction import _rust_bridge
from lib.tasks_pkg.compaction._ownership import compaction_owner_key
from lib.tasks_pkg.compaction._constants import _CONTEXT_BUDGET_DIAGNOSTIC_RATIO
from lib.tasks_pkg.compaction._layer1 import micro_compact
from lib.tasks_pkg.compaction._layer2 import force_compact_if_needed
from lib.tasks_pkg.compaction._timing import compaction_stage_timing
from lib.tasks_pkg.compaction._tokens import (
    _TASK_TOOL_SCHEMA, _count_tokens_authoritative, _estimate_total_tokens,
    _get_context_limit, _task_text_count_view, _usable_context,
)

logger = get_logger(__name__)


def _emit_compaction_analytics(task: dict, current_round: int, tokens_before: int,
                               msgs_before: int, messages: list, trigger: str) -> int:
    """Post-compaction observability: audit event + PostCompact hooks."""
    tokens_after = _estimate_total_tokens(messages)
    info = dict(_rust_bridge.call('pipeline_analytics_info', {
        'conv_id': str(compaction_owner_key(task) or ''), 'current_round': int(current_round),
        'tokens_before': int(tokens_before), 'tokens_after': int(tokens_after),
        'msgs_before': int(msgs_before), 'msgs_after': len(messages), 'trigger': str(trigger),
    }))
    try:
        audit_log('context_compact', **info)
    except Exception as e:
        logger.debug('[Compact] audit_log failed: %s', e)
    if task.get('aborted'):
        return tokens_after
    try:
        from lib.tasks_pkg.tool_hooks import run_post_compact_hooks
        run_post_compact_hooks(info, task)
    except Exception as e:
        logger.warning('[Compact] PostCompact hooks failed: %s', e, exc_info=True)
    return tokens_after


def _maybe_record_context_budget(
    messages: list, task: dict | None, *, used_tokens: int | None = None,
    current_round: int | None = None,
) -> None:
    """Record content-free budget pressure at most once per context window."""
    if not task or task.get('_contextBudgetDiagnosticRecorded'):
        return
    try:
        used = int(used_tokens) if used_tokens is not None else _estimate_total_tokens(messages)
        context_limit = _get_context_limit(task)
        usable = _usable_context(context_limit)
    except Exception as e:
        logger.debug('[TokenBudget] estimate failed: %s', e)
        return
    diag = _rust_bridge.call('pipeline_budget_diagnostic', {
        'used': int(used), 'context_limit': int(context_limit), 'usable': int(usable),
        'diagnostic_ratio': float(_CONTEXT_BUDGET_DIAGNOSTIC_RATIO),
        'current_round': current_round if isinstance(current_round, (int, bool, type(None))) else None,
    })
    if not diag.get('record'):
        return
    task['_contextBudgetDiagnosticRecorded'] = True
    from lib.tasks_pkg.context_composer import record_injection_diagnostic
    record_injection_diagnostic(
        task, 'context_budget',
        reason='automatic_compaction_owns_capacity; estimate=working_messages',
        metrics=dict(diag['metrics']),
    )
    try:
        audit_log('context_budget', **dict(diag['audit']))
    except Exception as e:
        logger.debug('[TokenBudget] diagnostic audit skipped: %s', e)


def applies_scheduled_compaction(task: dict) -> bool:
    """Only checkpoint-publishing root turns apply a scheduled compaction."""
    if not task.get('convId') or not task.get('_turnId') or task.get('_transientRuntime'):
        return False
    from lib.tasks_pkg.invocation import is_child_invocation
    from lib.tasks_pkg.model_replay import publishes_completed_checkpoint
    config = task.get('config') or {}
    compaction = config.get('compaction')
    if isinstance(compaction, dict) and compaction.get('disableForceCompact'):
        return False
    return not is_child_invocation(task) and publishes_completed_checkpoint(config)


def _read_scheduled_marker(task: dict):
    if not applies_scheduled_compaction(task):
        return None
    try:
        from lib.agent_core.store import get_conversation_store
        from lib.tasks_pkg.compaction._context_lifecycle import scheduled_working_view_compaction
        from lib.tasks_pkg.manager import task_user_id
        return scheduled_working_view_compaction(
            task['convId'], store=get_conversation_store(), user_id=task_user_id(task))
    except Exception as e:
        logger.warning('[Pipeline] scheduled compaction marker unavailable: %s', type(e).__name__)
        return None


def pending_scheduled_compaction(task: dict | None, messages: list) -> str:
    """Return the owner-scheduled request this working view still lacks, or ''."""
    if not task:
        return ''
    if task.pop('_scheduledCompactionRefresh', False):
        task.pop('_scheduledWorkingViewCompaction', None)
    if '_scheduledWorkingViewCompaction' not in task:
        task['_scheduledWorkingViewCompaction'] = _read_scheduled_marker(task) or None
    marker = task['_scheduledWorkingViewCompaction']
    if not marker or marker['requestId'] == task.get('_scheduledCompactionAttempted'):
        return ''
    from lib.tasks_pkg.compaction._handoff import handoff_scheduled_request_ids
    return '' if marker['requestId'] in handoff_scheduled_request_ids(messages) else marker['requestId']


def settle_scheduled_compaction(task: dict) -> bool:
    """Retire the marker once ordinary publication stored a view carrying it."""
    marker = task.get('_scheduledWorkingViewCompaction')
    if not marker or task.get('_modelReplayPublishStatus') != 'stored':
        return False
    from lib.tasks_pkg.compaction._handoff import handoff_scheduled_request_ids
    if marker['requestId'] not in handoff_scheduled_request_ids(task.get('messages') or []):
        return False
    try:
        from lib.agent_core.store import get_conversation_store
        from lib.tasks_pkg.compaction._context_lifecycle import clear_scheduled_working_view_compaction
        from lib.tasks_pkg.manager import task_user_id
        cleared = clear_scheduled_working_view_compaction(
            task['convId'], store=get_conversation_store(),
            user_id=task_user_id(task), request_id=marker['requestId'])
    except Exception as e:
        logger.warning('[Pipeline] scheduled compaction marker clear failed: %s', type(e).__name__)
        return False
    if cleared:
        task['_scheduledWorkingViewCompaction'] = None
        logger.info('[Pipeline] conv=%s scheduled compaction %s adopted', str(task.get('convId') or ''), marker['requestId'][:8])
    return cleared


def recompose_context_after_compaction(messages: list, task: dict | None = None):
    """Recompose all managed context after compaction."""
    if not task or task.get('aborted'):
        return
    cfg = task.get('config', {})
    project_path = cfg.get('projectPath', '')
    from lib.tasks_pkg.context_composer import (
        compact_context_snapshots, compose_task_context, disabled_context_blocks,
    )
    from lib.tasks_pkg.manager import task_user_id
    compose_task_context(
        messages, user_id=task_user_id(task), project_path=project_path,
        project_enabled=bool(project_path), memory_enabled=cfg.get('memoryEnabled', True),
        search_enabled=cfg.get('searchMode', '') in ('single', 'multi'),
        has_real_tools=bool(task.get('_contextHasRealTools', True)),
        conv_id=task.get('convId', ''), task=task, model=cfg.get('model', ''),
        system_prompt_mode=cfg.get('systemPromptMode', 'append'),
        tool_names=set(task.get('_contextToolNames') or ()),
        disabled_blocks=disabled_context_blocks(cfg),
    )
    messages[:] = compact_context_snapshots(messages)
    logger.info('[PostCompact] Re-composed managed context after compaction')


def settle_compaction_request_size(messages: list, task: dict, *, measurement: dict | None = None,
                                   tool_schema=_TASK_TOOL_SCHEMA) -> None:
    """Report the final prepared request, after all injections and admission."""
    pending = task.get('_compactionRequestSize')
    if not pending or task.get('aborted'):
        return
    tokens_after = (measurement or {}).get('totalTokens')
    if type(tokens_after) is int and tokens_after >= 0:
        method = str((measurement or {}).get('method') or 'final_admission')
    else:
        try:
            tokens_after, method = _count_tokens_authoritative(messages, task, tool_schema=tool_schema)
        except Exception as exc:
            logger.warning('[PostCompact] final request size unavailable: %s', type(exc).__name__)
            return
    task.pop('_compactionRequestSize', None)
    tokens_before = int(pending['tokensBefore'])
    reduction = (1 - tokens_after / max(1, tokens_before)) * 100
    conv_id = compaction_owner_key(task)
    logger.info('[PostCompact] conv=%s archive=%s request tokens: %d → %d (%.0f%% reduction, via %s)',
                conv_id if conv_id else '?', str(pending['archiveId'])[:12], tokens_before, tokens_after, reduction, method)
    try:
        from lib.agent_core.events import EventType, build_event
        from lib.tasks_pkg.manager import append_event
        append_event(task, build_event(
            EventType.COMPACTION_REQUEST_SIZE, archiveId=str(pending['archiveId']), convId=conv_id,
            tokensBefore=tokens_before, tokensAfter=int(tokens_after), tokenCountKind='estimated',
            reductionPct=round(reduction, 1), msgsAfter=len(messages), ts=int(time.time()),
        ))
    except Exception as exc:
        logger.warning('[PostCompact] request size report unavailable: %s', type(exc).__name__)


def run_compaction_pipeline(
    messages: list, current_round: int, task: dict | None = None, *,
    remaining_api_rounds: int | None = None,
):
    """Run the L1 → L2 → recompose → advanced compaction pipeline before each LLM call."""
    if task and task.get('aborted'):
        return
    conv_id = compaction_owner_key(task)
    logger.debug('[Pipeline] round=%d  conv=%s  messages=%d', current_round, conv_id if conv_id else '?', len(messages))
    if task is not None:
        try:
            from lib.tasks_pkg.tool_hooks import run_pre_compact_hooks
            run_pre_compact_hooks(messages, task)
        except Exception as e:
            logger.warning('[Pipeline] PreCompact hooks failed: %s', e, exc_info=True)
    if task and task.get('aborted'):
        return

    _comp_cfg = (task.get('config') or {}).get('compaction') if task else None
    _l1_cfg = _rust_bridge.call('pipeline_extract_l1_config', {
        'comp_cfg': {
            k: _comp_cfg[k] for k in (
                'disableDefaultL1', 'disableForceCompact', 'steps', 'ignore_cache_prefix',
                'constant_overrides', 'enable_paired_assistant_compact', 'enable_assistant_compact',
            ) if k in _comp_cfg
        } if isinstance(_comp_cfg, dict) else None,
    })
    _disable_l1, _disable_force, _l1_kwargs = bool(_l1_cfg['disableL1']), bool(_l1_cfg['disableForce']), dict(_l1_cfg['l1Kwargs'])
    if _l1_kwargs or _disable_l1 or _disable_force:
        logger.info('[Pipeline] conv=%s  compaction override: %s disableL1=%s disableForce=%s',
                    conv_id if conv_id else '?', sorted(_l1_kwargs), _disable_l1, _disable_force)
    if _disable_l1 and 'steps' not in _l1_kwargs:
        saved = 0
    else:
        _l1_view = _task_text_count_view(task, _TASK_TOOL_SCHEMA)
        with compaction_stage_timing('l1', task, current_round), (_l1_view.estimating() if _l1_view is not None else nullcontext()):
            saved = micro_compact(messages, conv_id=conv_id, task=task, **_l1_kwargs)
    if task and task.get('aborted'):
        return
    if saved > 0:
        logger.debug('[Pipeline] L1 saved ~%d tokens, now %d messages', saved, len(messages))

    _l2_measurement: dict = {}
    compacted = False
    scheduled_request = '' if _disable_force else pending_scheduled_compaction(task, messages)
    if scheduled_request:
        from lib.tasks_pkg.manager import claim_scheduled_compaction
        while scheduled_request and not claim_scheduled_compaction(task, scheduled_request):
            scheduled_request = pending_scheduled_compaction(task, messages)
    if scheduled_request:
        with compaction_stage_timing('l2', task, current_round):
            compacted = force_compact_if_needed(
                messages, task=task, force=True, _compaction_trigger='manual',
                _compaction_reason='owner-scheduled working-view compaction',
                _scheduled_request_id=scheduled_request, _compaction_round=current_round,
                _compaction_remaining_api_rounds=remaining_api_rounds, _measurement_out=_l2_measurement)
    elif not _disable_force:
        with compaction_stage_timing('l2', task, current_round):
            compacted = force_compact_if_needed(
                messages, task=task, _allow_head_truncate_fallback=True, _compaction_round=current_round,
                _compaction_remaining_api_rounds=remaining_api_rounds, _measurement_out=_l2_measurement)
    if task and task.get('aborted'):
        return

    _post_l2_tokens: int | None = None
    if compacted:
        with compaction_stage_timing('recompose', task, current_round):
            recompose_context_after_compaction(messages, task=task)
            if task and task.get('aborted'):
                return
            if task is not None:
                task['_contextBudgetDiagnosticRecorded'] = False
                _post_l2_tokens = _emit_compaction_analytics(
                    task, current_round, int(_l2_measurement.get('message_tokens') or 0),
                    int(_l2_measurement.get('message_count') or 0), messages,
                    trigger='manual' if scheduled_request else 'auto')
    if task and task.get('aborted'):
        return

    adv_saved = 0
    if task:
        _comp_cfg = (task.get('config') or {}).get('compaction')
        if isinstance(_comp_cfg, dict) and isinstance(_comp_cfg.get('advanced_steps'), list) and _comp_cfg['advanced_steps']:
            try:
                from lib.tasks_pkg.compaction._advanced import advanced_compact
                with compaction_stage_timing('advanced', task, current_round):
                    adv_saved = advanced_compact(
                        messages, conv_id=conv_id, task=task, advanced_steps=_comp_cfg['advanced_steps'],
                        constant_overrides=_comp_cfg.get('constant_overrides'),
                        ignore_cache_prefix=bool(_comp_cfg.get('ignore_cache_prefix', False)),
                    )
            except Exception as e:
                logger.error('[Pipeline] advanced_compact failed: %s', e, exc_info=True)
    if task and task.get('aborted'):
        return

    _assignment = task.get('_costExperiment') if task else None
    if isinstance(_assignment, dict) and _assignment.get('status') == 'assigned':
        _mutations = int(saved > 0) + int(bool(compacted)) + int(adv_saved > 0)
        if _mutations:
            task['_costExperimentCompactions'] = int(task.get('_costExperimentCompactions') or 0) + _mutations

    _cc = (task.get('config') or {}).get('compaction') if task else None
    _ignore_prefix = bool(_cc.get('ignore_cache_prefix', False)) if isinstance(_cc, dict) else False
    if (bool(compacted) or adv_saved > 0 or (saved > 0 and _ignore_prefix)) and conv_id:
        try:
            from lib.tasks_pkg.cache_tracking._roi import notify_compaction
            from lib.tasks_pkg.manager import task_user_id
            notify_compaction(conv_id, user_id=task_user_id(task))
        except Exception as e:
            logger.debug('[Pipeline] notify_compaction failed: %s', e)

    if adv_saved > 0:
        _diagnostic_tokens = None
    elif compacted:
        _diagnostic_tokens = _post_l2_tokens
    else:
        _measured = _l2_measurement.get('message_tokens')
        _diagnostic_tokens = int(_measured) if _measured is not None else None
    _maybe_record_context_budget(messages, task, used_tokens=_diagnostic_tokens, current_round=current_round)
