"""Register and start the executor bound to an accepted conversation attempt."""

from __future__ import annotations

from collections.abc import Callable
import threading
import time
from typing import Any

from lib.conversation_sync import _rust_bridge as _rb
from lib.conversation_sync.dispatch_contract import (
    AttemptDispatchCancelled,
    DEFERRED_INPUT_TRANSLATION_CONFIG_KEY,
    RESUME_MODEL_SWITCH_FROM_CONFIG_KEY,
)
from lib.log import get_logger, task_log_tag
from lib.observability import measure_task_startup
from lib.tasks_pkg.manager import cleanup_old_tasks, create_task

logger = get_logger(__name__)
_cmd, _pick = _rb.op("command_policy"), _rb.pick
_CLEANUP_TTL, _last_cleanup_ts, _cleanup_lock = 60.0, 0.0, threading.Lock()
_POLICY_KEYS = ("flowDefinition", "flowBuiltin", "flowId", "autopilot", RESUME_MODEL_SWITCH_FROM_CONFIG_KEY, "model")


def _throttled_cleanup_old_tasks():
    global _last_cleanup_ts
    now = time.time()
    with _cleanup_lock:
        if now - _last_cleanup_ts < _CLEANUP_TTL:
            return
        _last_cleanup_ts = now
    def _sweep():
        try:
            cleanup_old_tasks()
        except Exception:
            logger.warning("[TaskStart] background task cleanup sweep failed", exc_info=True)
    threading.Thread(target=_sweep, name="turn-start-task-cleanup", daemon=True).start()


def _prep_plan(config: dict[str, Any], *, aborted: bool = False, external_runtime: bool = False, has_flow_entry: bool = False, flow_selected_override: bool | None = None) -> dict[str, Any]:
    return _cmd("plan_task_start_preparation", config=_pick(config, *_POLICY_KEYS), aborted=aborted,
                external_runtime=external_runtime, has_flow_entry=has_flow_entry, now_ts=time.time(), flow_selected_override=flow_selected_override)


def _context_stage(name: str, details: dict | None = None):
    return measure_task_startup(f"context_{name}", details=details)


def _discard_unstarted_task(task: dict[str, Any], conv_id: str) -> None:
    try:
        from lib.tasks_pkg.manager import discard_task
        discard_task(task["id"], conv_id)
    except Exception:
        logger.exception("[Chat] Failed to discard unstarted task=%s conv=%s", task_log_tag(task["id"]), conv_id)


def _prepare_unbound_task_dispatch(task: dict[str, Any], conv_id: str, config: dict[str, Any], owner_user_id: int, abort_after_ts: float | None) -> tuple[dict[str, Any], Any, bool]:
    aborted = False
    if abort_after_ts is not None:
        from lib.conversation_sync.pending_abort import was_pending_abort_after
        with measure_task_startup("preparation_abort_fence"):
            aborted = was_pending_abort_after(conv_id, owner_user_id, abort_after_ts)
    from lib.orchestration.chat_flow_runner import resolve_chat_flow_entry
    plan = _prep_plan(config, aborted=aborted, external_runtime=bool(task.get("_externalRuntime")))
    if aborted:
        task.update(plan["abortTaskUpdates"])
        logger.info("[Chat] Task %s conv=%s — abort marker predates task registration", task_log_tag(task["id"]), conv_id)
    if plan["dropAutopilot"]:
        logger.info("[Chat] conv=%s autopilot dropped — an orchestration flow is selected", conv_id)
        config = task["config"] = {**config, "autopilot": False}
    flow_entry = resolve_chat_flow_entry(config)
    if flow_entry is not None and task.get("_externalRuntime"):
        err = _prep_plan(config, external_runtime=True, has_flow_entry=True)["externalRuntimeError"]
        from lib.tasks_pkg.external_runtime_bridge import ExternalRuntimeError
        raise ExternalRuntimeError(err["code"], err["message"], hint=err["hint"])
    return config, flow_entry, bool(plan["flowSelected"])


def start_conversation_attempt_executor(
    conv_id: str, config: dict[str, Any], *, abort_after_ts: float | None = None,
    on_task_registered: Callable[[str], None] | None = None, execution_clock=None, worker_context=None, application=None,
):
    from lib.agent_core.execution_clock import ExecutionClock
    from lib.conversation_sync.attempt_identity import is_conversation_attempt
    from lib.conversation_sync.execution_identity import ManualDetectAdmission, restore_execution_identity, restore_manual_detect_admission
    from lib.identity import require_user_id
    from lib.tasks_pkg.coordinator_policy import pin_coordinator_request_policy
    from lib.tasks_pkg.memory_listing import prepare_memory_listing
    from lib.tasks_pkg.persistence_wait import wait_for_persistence
    from lib.tasks_pkg.plan_mode import normalize_interaction_mode_runtime_config
    from lib.turn_lifecycle import build_api_messages

    if execution_clock is None:
        execution_clock = ExecutionClock.start()
    elif not isinstance(execution_clock, ExecutionClock):
        raise TypeError("conversation executor execution_clock must be ExecutionClock")
    if not is_conversation_attempt(config):
        raise ValueError("conversation executor requires an accepted attempt")
    owner_user_id = require_user_id(config.get("_turnOwnerUserId"), context="conversation executor")
    principal, attended = restore_execution_identity(config)
    detect_binding = restore_manual_detect_admission(config, principal, conv_id)
    if worker_context is not None:
        from lib.tasks_pkg.worker_binding import worker_task_identity
        worker_task_identity(worker_context, conversation_id=conv_id, attempt_id=config.get("_attemptId"), turn_id=config.get("_turnId"), principal=principal)
    config = normalize_interaction_mode_runtime_config(config)
    ctx_plan = _cmd("plan_task_start_context", conv_id=conv_id, turn_id=_rb.encode_for_validation(config.get("_turnId")),
                    attempt_id=_rb.encode_for_validation(config.get("_attemptId")), owner_user_id=owner_user_id)
    timing_identity, read_task = ctx_plan["timingIdentity"], ctx_plan["readTask"]
    with measure_task_startup("request_policy", identity=timing_identity):
        config = pin_coordinator_request_policy(conv_id, config, owner_user_id)
    prepare_memory_listing(config)
    with measure_task_startup("cleanup", identity=timing_identity):
        _throttled_cleanup_old_tasks()
    if worker_context is not None:
        read_task["_invocationAbortCheck"] = lambda: bool(worker_context.cancellation_requested)
    with measure_task_startup("context", identity=timing_identity):
        api_messages = wait_for_persistence(
            read_task, lambda: build_api_messages(conv_id, config.get("_turnId") or "", config, user_id=owner_user_id, observe_stage=_context_stage),
            label="turn.context.read", effect_free=True,
            stopping=(lambda: bool(worker_context.authority_lost or (worker_context.shutdown_event is not None and worker_context.shutdown_event.is_set()))) if worker_context is not None else False,
        )
    if api_messages is None:
        return None, "conversation_not_found"
    if not api_messages:
        return None, "empty_model_context"
    with measure_task_startup("registration", identity=timing_identity):
        task = create_task(conv_id, api_messages, config, user_id=owner_user_id, principal=principal, supersede=False,
                           execution_clock=execution_clock, **({"worker_context": worker_context} if worker_context is not None else {}))
    task["_attended"] = attended
    if detect_binding is not None:
        task["_manualDetectAdmission"] = ManualDetectAdmission(task["id"], principal, *detect_binding)
        if worker_context is not None and application is not None:
            task["_manualDetectHostShutdown"] = application.extensions.get("tofu_shutdown_requested")
    task_id = timing_identity["task_id"] = task["id"]
    try:
        with measure_task_startup("preparation", identity=timing_identity):
            if "_projectDispatchAdmission" in config:
                from lib.project_dispatch.admission import bind_account
                with measure_task_startup("preparation_account"):
                    bind_account(task)
            config, flow_entry, flow_selected = _prepare_unbound_task_dispatch(task, conv_id, config, owner_user_id, abort_after_ts)
            if not task.get("_externalRuntime"):
                from lib.tasks_pkg.native_application import bind_application_native_task
                with measure_task_startup("preparation_native"):
                    bind_application_native_task(task, flow=flow_entry is not None, application=application)
        if on_task_registered is not None:
            with measure_task_startup("binding", identity=timing_identity):
                on_task_registered(task_id)
        if not (task.get("config") or config).get(DEFERRED_INPUT_TRANSLATION_CONFIG_KEY):
            from lib.project_dispatch.request_budget import bind_source_account
            bind_source_account(task)
    except AttemptDispatchCancelled:
        _discard_unstarted_task(task, conv_id)
        raise
    except BaseException:
        _discard_unstarted_task(task, conv_id)
        logger.exception("[Chat] Pre-spawn task preparation/binding failed task=%s conv=%s", task_log_tag(task_id), conv_id)
        raise

    post = _prep_plan(config, has_flow_entry=flow_entry is not None, flow_selected_override=bool(flow_selected))
    if post["fallbackTaskUpdates"]:
        from lib.agent_core.events import EventType, build_event
        from lib.tasks_pkg.manager import append_event
        task.update(post["fallbackTaskUpdates"])
        append_event(task, build_event(EventType.MODEL_FALLBACK, **post["fallbackEventKwargs"]))
    if flow_entry is not None:
        task.update(post["flowTaskUpdates"])
        logger.info("[Chat] Queueing FLOW task %s for conv %s model=%s via=%s", task_log_tag(task_id), conv_id, config.get("model", "?"), flow_entry.__name__)
    else:
        logger.info("[Chat] Queueing task %s for conv %s model=%s", task_log_tag(task_id), conv_id, config.get("model", "?"))
    if worker_context is not None:
        from lib.tasks_pkg.spawn import run_task_inline
        run_task_inline(task, runner=flow_entry)
    else:
        try:
            from lib.tasks_pkg.spawn import spawn_task
            with measure_task_startup("submission", identity=timing_identity):
                spawn_task(task, **({"runner": flow_entry} if flow_entry else {}))
        except Exception:
            logger.exception("[Chat] Failed to start task %s conv=%s", task_log_tag(task_id), conv_id)
            _discard_unstarted_task(task, conv_id)
            return None, "executor_start_failed"
    return task_id, None


__all__ = ["start_conversation_attempt_executor"]
