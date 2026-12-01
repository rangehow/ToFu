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
_CLEANUP_TTL = 60.0
_last_cleanup_ts = 0.0
_cleanup_lock = threading.Lock()


def _run_cleanup_sweep():
    try:
        cleanup_old_tasks()
    except Exception:
        logger.warning("[TaskStart] background task cleanup sweep failed", exc_info=True)


def _throttled_cleanup_old_tasks():
    global _last_cleanup_ts
    now = time.time()
    with _cleanup_lock:
        if now - _last_cleanup_ts < _CLEANUP_TTL:
            return
        _last_cleanup_ts = now
    threading.Thread(target=_run_cleanup_sweep, name="turn-start-task-cleanup", daemon=True).start()


def _policy(config: dict[str, Any]) -> dict[str, Any]:
    probe = {
        k: _rb.encode_for_validation(config[k])
        for k in ("flowDefinition", "flowBuiltin", "flowId", "autopilot",
                  RESUME_MODEL_SWITCH_FROM_CONFIG_KEY, "model")
        if k in config
    }
    return _rb.call("command_policy", {"action": "resolve_task_start_policy", "config": probe})


def _announce_resume_model_switch(task: dict[str, Any], config: dict[str, Any]) -> None:
    pol = _policy(config)
    if not pol["announceSwitch"]:
        return
    from lib.agent_core.events import EventType, build_event
    from lib.tasks_pkg.manager import append_event
    switch_from, switch_to = pol["switchFrom"], pol["switchTo"]
    task["_fallback_from"] = switch_from
    task["_fallback_model"] = switch_to
    task["_fallback_kind"] = "user_switch"
    task["_fallback_reason"] = ""
    append_event(task, build_event(
        EventType.MODEL_FALLBACK,
        fallbackModel=switch_to, fallbackFrom=switch_from,
        fallbackKind="user_switch", fallbackReason="",
    ))


def _context_stage(name: str, details: dict | None = None):
    return measure_task_startup(f"context_{name}", details=details)


def _discard_unstarted_task(task: dict[str, Any], conv_id: str) -> None:
    task_id = task["id"]
    try:
        from lib.tasks_pkg.manager import discard_task
        discard_task(task_id, conv_id)
    except Exception:
        logger.exception("[Chat] Failed to discard unstarted task=%s conv=%s",
                         task_log_tag(task_id), conv_id)


def _prepare_unbound_task_dispatch(
    task: dict[str, Any], conv_id: str, config: dict[str, Any],
    owner_user_id: int, abort_after_ts: float | None,
) -> tuple[dict[str, Any], Any, bool]:
    task_id = task["id"]
    if abort_after_ts is not None:
        from lib.conversation_sync.pending_abort import was_pending_abort_after
        with measure_task_startup("preparation_abort_fence"):
            aborted = was_pending_abort_after(conv_id, owner_user_id, abort_after_ts)
        if aborted:
            task["aborted"] = True
            task["_abort_timestamp"] = time.time()
            task["_abort_reason"] = "send_abort_race"
            logger.info("[Chat] Task %s conv=%s — abort marker predates task registration",
                        task_log_tag(task_id), conv_id)
    pol = _policy(config)
    flow_selected = bool(pol["flowSelected"])
    if pol["dropAutopilot"]:
        logger.info("[Chat] conv=%s autopilot dropped — an orchestration flow is selected", conv_id)
        config = dict(config)
        config["autopilot"] = False
        task["config"] = config
    from lib.orchestration.chat_flow_runner import resolve_chat_flow_entry
    flow_entry = resolve_chat_flow_entry(config)
    if task.get("_externalRuntime") and flow_entry is not None:
        from lib.tasks_pkg.external_runtime_bridge import ExternalRuntimeError
        raise ExternalRuntimeError(
            "external_runtime_interactive_only",
            "Antigravity (本机 CLI) 仅支持交互式普通对话，不支持工作流或 Goal Mode。",
            hint=(
                "请切换为标准对话模式，或改选模型路由中的 API 模型。\n"
                "Antigravity local CLI supports interactive standard chat turns only."
            ),
        )
    return config, flow_entry, flow_selected


def start_conversation_attempt_executor(
    conv_id: str, config: dict[str, Any], *,
    abort_after_ts: float | None = None,
    on_task_registered: Callable[[str], None] | None = None,
    execution_clock=None, worker_context=None, application=None,
):
    from lib.agent_core.execution_clock import ExecutionClock
    from lib.conversation_sync.attempt_identity import is_conversation_attempt
    from lib.conversation_sync.execution_identity import (
        ManualDetectAdmission, restore_execution_identity, restore_manual_detect_admission,
    )
    from lib.identity import require_user_id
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
        worker_task_identity(
            worker_context, conversation_id=conv_id,
            attempt_id=config.get("_attemptId"), turn_id=config.get("_turnId"), principal=principal,
        )
    from lib.tasks_pkg.coordinator_policy import pin_coordinator_request_policy
    from lib.tasks_pkg.memory_listing import prepare_memory_listing
    from lib.tasks_pkg.persistence_wait import wait_for_persistence
    from lib.tasks_pkg.plan_mode import normalize_interaction_mode_runtime_config
    from lib.turn_lifecycle import build_api_messages
    config = normalize_interaction_mode_runtime_config(config)
    timing_identity = {
        "conversation_id": conv_id, "turn_id": config.get("_turnId"),
        "attempt_id": config.get("_attemptId"), "user_id": owner_user_id,
    }
    with measure_task_startup("request_policy", identity=timing_identity):
        config = pin_coordinator_request_policy(conv_id, config, owner_user_id)
    prepare_memory_listing(config)
    with measure_task_startup("cleanup", identity=timing_identity):
        _throttled_cleanup_old_tasks()
    read_task: dict[str, Any] = {
        "id": "conversation-context:" + str(config.get("_attemptId") or ""),
        "convId": conv_id,
    }
    if worker_context is not None:
        read_task["_invocationAbortCheck"] = lambda: bool(worker_context.cancellation_requested)
    with measure_task_startup("context", identity=timing_identity):
        api_messages = wait_for_persistence(
            read_task,
            lambda: build_api_messages(
                conv_id, config.get("_turnId") or "", config,
                user_id=owner_user_id, observe_stage=_context_stage,
            ),
            label="turn.context.read", effect_free=True,
            stopping=(
                lambda: bool(
                    worker_context.authority_lost
                    or (worker_context.shutdown_event is not None and worker_context.shutdown_event.is_set())
                )
                if worker_context is not None else False
            ),
        )
    if api_messages is None:
        return None, "conversation_not_found"
    if not api_messages:
        return None, "empty_model_context"

    with measure_task_startup("registration", identity=timing_identity):
        task = create_task(
            conv_id, api_messages, config, user_id=owner_user_id, principal=principal,
            supersede=False, execution_clock=execution_clock,
            **({"worker_context": worker_context} if worker_context is not None else {}),
        )
    task["_attended"] = attended
    if detect_binding is not None:
        task["_manualDetectAdmission"] = ManualDetectAdmission(task["id"], principal, *detect_binding)
        if worker_context is not None and application is not None:
            task["_manualDetectHostShutdown"] = application.extensions.get("tofu_shutdown_requested")
    task_id = task["id"]
    timing_identity["task_id"] = task_id

    try:
        with measure_task_startup("preparation", identity=timing_identity):
            if "_projectDispatchAdmission" in config:
                from lib.project_dispatch.admission import bind_account
                with measure_task_startup("preparation_account"):
                    bind_account(task)
            config, flow_entry, flow_selected = _prepare_unbound_task_dispatch(
                task, conv_id, config, owner_user_id, abort_after_ts,
            )
            if not task.get("_externalRuntime"):
                from lib.tasks_pkg.native_application import bind_application_native_task
                with measure_task_startup("preparation_native"):
                    bind_application_native_task(
                        task, flow=flow_entry is not None, application=application
                    )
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
        logger.exception("[Chat] Pre-spawn task preparation/binding failed task=%s conv=%s",
                         task_log_tag(task_id), conv_id)
        raise
    _announce_resume_model_switch(task, config)

    cfg_model = config.get("model", "?")
    if flow_entry is not None:
        task["flow_mode"] = True
        task["_flow_managed"] = True
        task["_flow_phase"] = "working"
        task["_flow_iteration"] = 0
        if flow_selected:
            task["_flow_projection"] = "flow"
        logger.info("[Chat] Queueing FLOW task %s for conv %s model=%s via=%s",
                    task_log_tag(task_id), conv_id, cfg_model, flow_entry.__name__)
    else:
        logger.info("[Chat] Queueing task %s for conv %s model=%s",
                    task_log_tag(task_id), conv_id, cfg_model)
    if worker_context is not None:
        from lib.tasks_pkg.spawn import run_task_inline
        run_task_inline(task, runner=flow_entry)
    else:
        try:
            from lib.tasks_pkg.spawn import spawn_task
            with measure_task_startup("submission", identity=timing_identity):
                spawn_task(task, **({"runner": flow_entry} if flow_entry else {}))
        except Exception:
            logger.exception("[Chat] Failed to start task %s conv=%s",
                             task_log_tag(task_id), conv_id)
            _discard_unstarted_task(task, conv_id)
            return None, "executor_start_failed"
    return task_id, None


__all__ = ["start_conversation_attempt_executor"]
