"""Stateless application service for conversation turn commands.

Request validation, config scrubbing, error envelopes, steer quoting,
queue/steer delivery shaping, file-change CAS transitions, and resume
checkpoint carry execute in `packages/tofu-conversation-sync`.
"""

from __future__ import annotations

from collections.abc import Callable, Mapping
from dataclasses import dataclass
import time
from typing import Any, Protocol
import uuid

from lib.agent_core.execution_clock import ExecutionClock
from lib.conversation_sync import _rust_bridge as _rb
from lib.conversation_sync.dispatch_contract import (
    ATTEMPT_DISPATCH_REQUEST_STARTED_AT_MS_CONFIG_KEY,
    CONVERSATION_EXECUTOR_DISPATCH_MODE,
    DEFERRED_INPUT_TRANSLATION_CONFIG_KEY,
    RESUME_MODEL_SWITCH_FROM_CONFIG_KEY,
)
from lib.conversation_sync.execution_identity import (
    RESERVED_EXECUTION_FIELDS,
    capture_execution_identity,
    restore_execution_identity,
    restore_manual_detect_admission,
)
from lib.conversation_sync.settings_policy import PRIVATE_CONVERSATION_SETTING_KEYS
from lib.error_envelope import BadRequest, make_envelope, task_start_failure_cause
from lib.llm.diagnostic_timing import timed_call
from lib.log import get_logger
from lib.observability import measure_task_startup
from lib.plan_contract import plan_execution_document
from lib.tool_results.tool_round_replay import (
    checkpoint_retention_positions,
    pair_announced_tool_calls,
    scan_replayable_tool_round_prefix,
)
from lib.translate.observability import observed_turn_command
from lib.turn_lifecycle import (
    LifecycleConflict,
    LifecycleNotFound,
    abort_attempt,
    activate_queued_turn_pair,
    append_settled_turn,
    attempt_dispatch_lock,
    bind_task,
    claim_attempt_start,
    commit_user_steer,
    create_attempt,
    create_branch_lane,
    create_turn_pair,
    delete_branch_lane,
    delete_turns,
    fail_start,
    get_attempt,
    get_conversation_revision,
    get_turn,
    hydrate_user_steer,
    lane_turns_newest_first,
    list_dispatchable_attempts,
    projection_with_committed_steer_authors,
    record_turn_perception,
    update_turn_projection,
)
from lib.turn_projection_segments import (
    projection_with_restored_browser_evidence,
    public_turn_with_stable_segments,
    public_value_with_stable_segments,
)

logger = get_logger(__name__)
_cmd = _rb.op("command_policy")
_enc = _rb.encode_for_validation
_RESERVED_KEYS_SORTED = sorted(RESERVED_EXECUTION_FIELDS)
_PRIVATE_SETTINGS_SORTED = sorted(PRIVATE_CONVERSATION_SETTING_KEYS)
_RESUME_MODEL_SWITCH_OPERATIONS = frozenset({"continue", "checkpoint_resume", "answer_guidance"})
_RESUME_FILE_CARRY_OPERATIONS = _RESUME_MODEL_SWITCH_OPERATIONS
RESTART_REPEATED_CALLS_KEY = "_restartRepeatedCallIds"


def _lane_busy(error: BaseException) -> bool:
    return isinstance(error, LifecycleConflict) and error.code == "lane_busy"


def _bind_accepted_dispatch(result, user_id, *, trusted_dispatch=None, recovered_config=None):
    if not result.get("_needsStart") or (trusted_dispatch is None and recovered_config is None):
        return
    turn, attempt = result["turn"], result["attempt"]
    if result.get("idempotentReplay") and turn.get("currentAttemptId") != attempt["attemptId"]:
        return
    from lib.project_dispatch.repository import ProjectDispatchError, transient_dispatch_failure
    try:
        if recovered_config is not None:
            from lib.project_dispatch.admission import continue_recovered_execution
            continue_recovered_execution(recovered_config, turn["turnId"], attempt["attemptId"])
        else:
            trusted_dispatch.continue_execution(turn["turnId"], attempt["attemptId"])
    except (ProjectDispatchError, PermissionError) as error:
        if not transient_dispatch_failure(error):
            fail_start(attempt["attemptId"], attempt_start_error_envelope(error),
                       user_id=user_id, only_if_unbound=True)
        raise


def _owes_input_translation(projection: Any, config: Mapping[str, Any]) -> bool:
    if not isinstance(projection, Mapping) or projection.get("_translateDone"):
        return False
    content = projection.get("content")
    if not isinstance(content, str) or not content.strip():
        return False
    from lib.conv_config import resolve_auto_translate
    return bool(resolve_auto_translate(config))


def _durable_dispatch_config(config: Mapping[str, Any], request_started_at: float) -> dict[str, Any]:
    return {**config, **_cmd("durable_dispatch_config", config={}, request_started_at=float(request_started_at))}


def _resume_model_switch_from(conversation_id: str, turn_id: str, user_id: Any, new_model: str) -> str:
    if not new_model:
        return ""
    parent_id = str((get_turn(conversation_id, turn_id, user_id=user_id, include_projection=False) or {}).get("parentTurnId") or "")
    if not parent_id:
        return ""
    parent = get_turn(conversation_id, parent_id, user_id=user_id) or {}
    return _cmd("extract_resume_model_switch_from",
                parent_turn=_enc(dict(parent)) if isinstance(parent, Mapping) else None, new_model=new_model)


def _without_client_plan_authority(projection: Mapping[str, Any], *, allow_proposed_plan: bool = False) -> dict[str, Any]:
    return _rb.filter_mapping_keys(
        projection, op="command_policy", action="without_client_plan_authority",
        payload_key="projection", excluded_key="reserved_keys", excluded=_RESERVED_KEYS_SORTED,
        extra={"allow_proposed_plan": bool(allow_proposed_plan)},
    )


def _steer_text_with_reply_quotes(text: str, quotes: Any) -> str:
    return _cmd("steer_text_with_reply_quotes", text=text, quotes=_enc(quotes))


def _turn_holds_steer(turn: Any, block_id: str) -> bool:
    return bool(_cmd("turn_holds_steer", turn=_enc(dict(turn)) if isinstance(turn, Mapping) else None, block_id=block_id))


def _earlier_turn_holds_steer(
    conversation_id: str, lane_id: str, block_id: str, *, live_turn: Any, user_id: Any,
) -> bool:
    from lib.storage.errors import StorageError
    ordinal = live_turn.get("ordinal") if isinstance(live_turn, Mapping) else None
    try:
        for turn, _attempt in lane_turns_newest_first(
            conversation_id, lane_id, user_id=user_id,
            before_ordinal=ordinal if type(ordinal) is int else None,
        ):
            if _turn_holds_steer(turn, block_id):
                return True
    except StorageError:
        logger.warning("Conversation %s lane %s unreadable while looking for steer %s",
                       conversation_id, lane_id, block_id, exc_info=True)
    return False


BuildUserMessage = Callable[[Mapping[str, Any], Mapping[str, Any], str, Any], Any]
WasAbortedAfter = Callable[[str, Any, float], bool]


class StartTask(Protocol):
    def __call__(
        self, conversation_id: str, config: dict[str, Any], request_data: Mapping[str, Any],
        abort_after_ts: float | None, on_task_registered: Callable[[str], None], *,
        execution_clock: ExecutionClock | None = None,
    ) -> tuple[str, Any]: ...


MutateFileChanges = Callable[[str, str, str, Any], Mapping[str, Any]]
RetainAttachments = Callable[[Mapping[str, Any], Any], None]


@dataclass(frozen=True, slots=True)
class CommandOutcome:
    value: dict[str, Any]
    notify_legacy_clients: bool = True


class AttemptStartFailure(RuntimeError):
    def __init__(self, latest_turn: Mapping[str, Any] | None, envelope: Mapping[str, Any] | None = None) -> None:
        self.envelope = dict(envelope) if envelope is not None else attempt_start_error_envelope()
        super().__init__(self.envelope["message"])
        self.latest_turn = dict(latest_turn or {})


def attempt_start_error_envelope(error: BaseException | None = None) -> dict[str, Any]:
    if error is None:
        return make_envelope("task_start_failed",
                             detail="The durable attempt was created, but no executor task started.",
                             context="turn-start", source="conversation-turn-command")
    cause = task_start_failure_cause(error)
    return make_envelope("task_start_failed",
                         detail=f"The durable attempt was created, but no executor task started: {cause['detail']}",
                         context="turn-start", source="conversation-turn-command",
                         raw=str(error), hint=cause["hint"])


def _worker_turn_binding(conversation_id: str, turn_id: str, user_id: Any):
    from lib.project_dispatch.admission import turn_dispatch
    from lib.project_dispatch.repository import ProjectDispatchError, transient_dispatch_failure
    turn = get_turn(conversation_id, turn_id, user_id=user_id, include_projection=False)
    current = turn.get("currentAttemptId")
    if not current:
        return None
    trusted = turn_dispatch(
        conversation_id, turn,
        get_attempt(current, user_id=user_id, include_execution_config=True).get("config"),
        user_id=user_id,
    )
    if trusted is None:
        return None
    try:
        trusted.checked()
    except (ProjectDispatchError, PermissionError) as error:
        if transient_dispatch_failure(error):
            raise
        raise LifecycleConflict(
            "worker_binding_refused",
            "This Worker conversation runs under its Coordinator assignment, which can "
            f"no longer authorize a resume: {error}. Ask its Coordinator to continue or "
            "re-dispatch the work; a Continue here would run it outside its grant.",
            turn,
        ) from error
    return trusted


def _refuse_scheduled_execution_identity(config: Mapping[str, Any]) -> None:
    from lib.project_dispatch.admission import WORKSPACE_TASK_KEY
    from lib.tasks_pkg.spawn import task_identity_scheduled
    identity = str(config.get(WORKSPACE_TASK_KEY) or "")
    if identity and task_identity_scheduled(identity):
        raise LifecycleConflict(
            "lane_busy",
            f"Execution {identity} has not finished in this process yet; its "
            "continuation can start once that attempt has exited.",
        )


def executor_start_error_envelope(exc, config):
    from lib.model_routing.domain import ModelRoutingError
    from lib.tasks_pkg.external_runtime_bridge import ExternalRuntimeError
    if isinstance(exc, ExternalRuntimeError):
        return exc.to_envelope(model=str(config.get("model") or ""), context="turn-start")
    if isinstance(exc, ModelRoutingError):
        spec = _cmd("model_routing_error_envelope_spec", kind=str(getattr(exc, "kind", "") or ""),
                    raw_error=str(exc), config={k: _enc(config[k]) for k in ("model", "modelRef") if k in config})
        if spec["kind"] == "envelope":
            return make_envelope(spec["errorType"], **spec["kwargs"])
        envelope = attempt_start_error_envelope(exc)
        return dict(envelope, model=spec["model"]) if spec["model"] and not envelope.get("model") else envelope
    return attempt_start_error_envelope(exc)


def _capture_task_principal_tenant(config, user_id, principal):
    return capture_execution_identity(config, user_id, principal, issue_capabilities=True)


def restore_accepted_attempt_config(turn, attempt, *, user_id, accepted_config=None):
    operation = attempt["operation"]
    if accepted_config is None:
        accepted_config = get_attempt(attempt["attemptId"], user_id=user_id, include_execution_config=True).get("config")
    if not isinstance(accepted_config, Mapping):
        raise ValueError("Accepted attempt config must be an object")
    stamped = _cmd(
        "assemble_restored_attempt_config",
        accepted_config={k: _enc(accepted_config[k]) for k in ("_turnPrincipalTenantId",) if k in accepted_config},
        turn={k: _enc(turn.get(k)) for k in ("turnId", "actor", "kind")},
        attempt={k: _enc(attempt.get(k)) for k in ("attemptId", "operation")},
        user_id=_enc(user_id),
    )
    config = {k: v for k, v in accepted_config.items() if k != ATTEMPT_DISPATCH_REQUEST_STARTED_AT_MS_CONFIG_KEY}
    config.update(stamped)
    config["_turnOwnerUserId"] = user_id
    principal, _ = restore_execution_identity(config)
    binding = restore_manual_detect_admission(config, principal, turn.get("conversationId"))
    if binding is not None and (attempt.get("conversationId"), attempt.get("turnId"), attempt.get("attemptId")) != binding:
        raise PermissionError("Detect command references a different accepted attempt")
    projection = _without_repeatable_restart_cut(operation, turn, turn.get("projection") or {}, config)
    config.update(_resume_executor_config(operation, projection, config.get("_humanGuidanceAnswer")))
    if operation in _RESUME_MODEL_SWITCH_OPERATIONS:
        from copy import deepcopy
        from lib.tasks_pkg.compaction._resume_projection import resume_background_digest, resume_execution_digest
        background_receipts = deepcopy(projection.get("_bgCommandInjects") or [])
        config.update(
            _resumeExecutionDigest=resume_execution_digest(projection.get("content"), projection.get("thinking")),
            _resumeBackgroundReceipts=background_receipts,
            _resumeBackgroundDigest=resume_background_digest(background_receipts),
        )
    if operation in _RESUME_FILE_CARRY_OPERATIONS and "checkpointModifiedFileList" not in config:
        config.update(_journal_resume_file_fields(turn, config))
    return config


def _without_repeatable_restart_cut(operation, turn, projection, config):
    from lib.turn_verdict import PAUSE_SETTLEMENT_CAUSES
    if operation not in ("continue", "checkpoint_resume") or (turn.get("settlement") or {}).get("cause") not in PAUSE_SETTLEMENT_CAUSES:
        return projection
    from lib.conversation_sync.worker_recovery import isolated_worktree
    from lib.tools.restart_effect_class import repeatable_restart_cut_batch, without_positions
    rounds = projection.get("toolRounds")
    batch = repeatable_restart_cut_batch(rounds, worktree=isolated_worktree({"config": config}))
    if not batch:
        return projection
    config[RESTART_REPEATED_CALLS_KEY] = [rounds[i]["toolCallId"] for i in batch]
    logger.info("[RestartResume] turn=%s replays without its cut batch: %s", turn.get("turnId"),
                ", ".join(f"{rounds[i].get('toolName')} {rounds[i]['toolCallId']}" for i in batch))
    return {**projection, "toolRounds": without_positions(rounds, batch)}


def _refuse_turn_after_shutdown_quiesce() -> None:
    from lib.tasks_pkg.manager import task_admission_closed
    if task_admission_closed():
        raise LifecycleConflict("lane_busy", "The server is stopping; this turn starts after the restart.")


class ConversationTurnCommandService:
    """Apply command DTOs with explicit owner identity and injected gateways."""

    def __init__(
        self, *, build_user_message: BuildUserMessage, was_aborted_after: WasAbortedAfter,
        start_task: StartTask | None = None, mutate_file_changes: MutateFileChanges | None = None,
        retain_attachments: RetainAttachments | None = None,
    ) -> None:
        self._build_user_message = build_user_message
        self._was_aborted_after = was_aborted_after
        self._start_task = start_task
        self._mutate_file_changes = mutate_file_changes
        self._retain_attachments = retain_attachments

    def _finish_turn_ack(self, result: dict[str, Any], conversation_id: str, user_id: Any, *, turn_id: str | None = None) -> CommandOutcome:
        tid = turn_id or result["turn"]["turnId"]
        result["turn"] = get_turn(conversation_id, tid, user_id=user_id)
        result["attempt"] = get_attempt(result["attempt"]["attemptId"], user_id=user_id)
        result["conversationRevision"] = get_conversation_revision(conversation_id, user_id=user_id)
        result["conversationId"] = conversation_id
        return CommandOutcome(_public_result(result))

    @observed_turn_command
    def create_turn(
        self, conversation_id: str, user_id: Any, body: Mapping[str, Any], *,
        request_started_at: float, execution_clock: ExecutionClock | None = None,
        principal=None, trusted_goal_objective: str | None = None,
        trusted_goal_recovery_source: str | None = None,
        trusted_goal_recovery_abort_after: float | None = None,
        trusted_review_source: tuple[str, str, str] | None = None,
        trusted_usage_recovery_revision: int | None = None,
        trusted_dispatch=None,
    ) -> CommandOutcome:
        _refuse_turn_after_shutdown_quiesce()
        data = dict(body)
        val = _cmd("validate_create_turn_input", data={
            "commandId": _enc(data.get("commandId")),
            "config": {"model": _enc(data["config"].get("model"))} if isinstance(data.get("config"), Mapping) else _enc(data.get("config")),
        })
        if not val["ok"]:
            raise BadRequest(val["message"], field=val["field"])
        command_id = val["commandId"]
        from lib.tasks_pkg.plan_mode import (
            normalize_interaction_mode_conversation_settings,
            normalize_interaction_mode_runtime_config,
            plan_mode_enabled,
        )
        config = normalize_interaction_mode_runtime_config(data.get("config") or {})
        if trusted_dispatch is not None:
            from lib.project_dispatch.admission import TrustedDispatch
            if not isinstance(trusted_dispatch, TrustedDispatch):
                raise PermissionError("Project dispatch requires internal validated admission")
            config = trusted_dispatch.capture(config, user_id, principal, conversation_id)
            _refuse_scheduled_execution_identity(config)
        else:
            config = _capture_task_principal_tenant(config, user_id, principal)
        from lib.conversation_sync.workspace import resolve_workspace_config
        config = resolve_workspace_config(config, conversation_id, user_id)
        kept = set(_cmd("scrub_create_turn_config", config={k: True for k in config if isinstance(k, str)}))
        config = {k: v for k, v in config.items() if not isinstance(k, str) or k in kept}

        input_projection, raw_message = data.get("inputTurn"), data.get("message")
        command_identity = {"conversation_id": conversation_id, "user_id": user_id}
        if input_projection is None and isinstance(raw_message, Mapping):
            with measure_task_startup("input_build", identity=command_identity):
                input_projection = self._build_user_message(raw_message, config, conversation_id, user_id)
            if _owes_input_translation(input_projection, config):
                config[DEFERRED_INPUT_TRANSLATION_CONFIG_KEY] = True
        if input_projection is None:
            input_projection = data.get("input", raw_message or "")
        if isinstance(input_projection, Mapping):
            input_projection = _without_client_plan_authority(input_projection)
            if trusted_usage_recovery_revision is None:
                input_projection.pop("usageRecovery", None)
            if trusted_goal_objective is None:
                input_projection.pop("_goalContinuation", None)

        grant_ts = float(trusted_dispatch.validated()["grant"]["createdAt"]) if trusted_dispatch is not None else None
        guards = _cmd(
            "validate_create_turn_guards",
            autopilot=config.get("autopilot") is True,
            input_has_goal_continuation=isinstance(input_projection, Mapping) and input_projection.get("_goalContinuation") is True,
            request_started_at=float(request_started_at),
            trusted_goal_objective=trusted_goal_objective,
            trusted_goal_recovery_source=str(trusted_goal_recovery_source) if trusted_goal_recovery_source else None,
            trusted_goal_recovery_abort_after=float(trusted_goal_recovery_abort_after) if trusted_goal_recovery_abort_after is not None else None,
            trusted_review_source_present=trusted_review_source is not None,
            trusted_dispatch_grant_created_at=grant_ts,
            trusted_usage_recovery_revision_present=trusted_usage_recovery_revision is not None,
        )
        config.update(guards["configUpdates"])
        if trusted_review_source is not None:
            from lib.acceptance.continuity import capture_review_source
            from lib.conversation_sync.execution_identity import REVIEW_SOURCE_CONFIG_KEY
            config[REVIEW_SOURCE_CONFIG_KEY] = capture_review_source(conversation_id, *trusted_review_source, principal=principal)
        if config.get("autopilot") is True:
            from lib.goal_runs.objective import is_real_human_projection, projection_text
            objective = str(trusted_goal_objective or "").strip()
            if not objective and (not isinstance(input_projection, Mapping) or is_real_human_projection(input_projection)):
                objective = projection_text(input_projection)
            if objective:
                config["_goalObjective"] = objective
            if guards["trustedGoalContinuation"]:
                config["_goalContinuationCommand"] = True

        cancellation_started_at = float(guards["cancellationStartedAt"])
        if self._was_aborted_after(conversation_id, user_id, cancellation_started_at):
            try:
                revision = get_conversation_revision(conversation_id, user_id=user_id)
            except LifecycleNotFound:
                revision = 0
            return CommandOutcome({"aborted": True, "conversationId": conversation_id, "conversationRevision": revision},
                                  notify_legacy_clients=False)

        raw_defaults = data.get("conversation")
        conversation_defaults = None
        if isinstance(raw_defaults, Mapping):
            conversation_defaults = _cmd(
                "prepare_create_turn_defaults",
                raw_defaults=_enc(dict(raw_defaults)),
                config=_enc({k: config[k] for k in ("autopilot", "activeFlow", "imageGenMode", "delegateMode") if k in config}),
                raw_message={"text": str(raw_message.get("text") or "")} if isinstance(raw_message, Mapping) else None,
                plan_mode=bool(plan_mode_enabled(config)),
                private_setting_keys=_PRIVATE_SETTINGS_SORTED,
            )
            conversation_defaults["settings"] = normalize_interaction_mode_conversation_settings(conversation_defaults["settings"])

        output_actor, output_kind = str(data.get("actor") or "assistant"), str(data.get("kind") or "reply")
        if plan_mode_enabled(config):
            from lib.tasks_pkg.plan_mode import interaction_mode_generated_turn_identity
            output_actor, output_kind = interaction_mode_generated_turn_identity(config)
        expected_conversation_revision = None
        if trusted_dispatch is not None:
            assignment = trusted_dispatch.validated()
            if assignment["execution"] is None and (assignment["request"].get("coordinatorWake") or {}).get("reason") == "results":
                from lib.project_dispatch.admission import repository_for
                from lib.project_dispatch.continuation import results_wake_observed
                expected_conversation_revision = get_conversation_revision(conversation_id, user_id=user_id)
                if results_wake_observed(repository_for(trusted_dispatch.binding), assignment):
                    raise LifecycleConflict("coordinator_results_observed", "A later Turn saw the results")
        strict_lane = bool(guards["strictLane"])
        try:
            with measure_task_startup("turn_persist", identity=command_identity, deferral=_lane_busy) as bind_identity:
                result = timed_call(
                    "turn_persist", create_turn_pair, conversation_id,
                    command_id=command_id, input_projection=input_projection,
                    config=_durable_dispatch_config(config, request_started_at),
                    lane_id=str(data.get("laneId") or "main"), parent_turn_id=data.get("parentTurnId"),
                    kind=output_kind, output_actor=output_actor, run_id=str(data.get("runId") or ""),
                    user_id=user_id, input_actor=str(data.get("inputActor") or "human"),
                    input_kind=str(data.get("inputKind") or "input"),
                    require_parent_is_lane_tail=bool(data.get("requireParentIsLaneTail", False)),
                    expected_parent_projection_revision=trusted_usage_recovery_revision,
                    expected_conversation_revision=expected_conversation_revision,
                    require_parent_not_stopped=bool(data.get("requireParentNotStopped", False)),
                    require_lane_idle=strict_lane, reject_if_human_queued=strict_lane,
                    conversation_defaults=conversation_defaults, dispatch_mode=CONVERSATION_EXECUTOR_DISPATCH_MODE,
                    input_presentation_id=f"{command_id}:input", output_presentation_id=f"{command_id}:output",
                )
                turn_identity = {"turn_id": result["turn"]["turnId"], "attempt_id": result["attempt"]["attemptId"]}
                bind_identity(turn_identity)
        except LifecycleConflict as exc:
            if exc.code != "lane_busy" or trusted_dispatch is not None or trusted_usage_recovery_revision is not None:
                raise
            delivered = self._deliver_while_running(
                conversation_id, user_id, data, config, input_projection, raw_message, exc,
                output_actor=output_actor, output_kind=output_kind, conversation_defaults=conversation_defaults,
                request_started_at=request_started_at, trusted_goal_objective=trusted_goal_objective,
            )
            if delivered is None:
                raise
            self._retain_accepted_attachments(input_projection, user_id)
            return CommandOutcome(delivered)

        _bind_accepted_dispatch(result, user_id, trusted_dispatch=trusted_dispatch)
        self._retain_accepted_attachments(input_projection, user_id)
        attempt_identity = {**command_identity, **turn_identity}
        with measure_task_startup("executor_start", identity=attempt_identity):
            timed_call("executor_start", self._start_accepted_attempt, result, user_id, config, data,
                       abort_after_ts=cancellation_started_at, execution_clock=execution_clock)
        with measure_task_startup("acknowledgement", identity=attempt_identity):
            result["turn"] = timed_call("acknowledgement_read", get_turn, conversation_id, result["turn"]["turnId"], user_id=user_id)
            result["attempt"] = timed_call("acknowledgement_read", get_attempt, result["attempt"]["attemptId"], user_id=user_id)
            result["conversationRevision"] = timed_call("acknowledgement_read", get_conversation_revision, conversation_id, user_id=user_id)
        result["conversationId"] = conversation_id
        return CommandOutcome(_public_result(result))

    def usage_recovery(self, conversation_id: str, turn_id: str, user_id: Any) -> CommandOutcome:
        from .usage_recovery import prepare_usage_recovery
        return CommandOutcome(prepare_usage_recovery(conversation_id, turn_id, user_id).preview, notify_legacy_clients=False)

    def recover_usage(
        self, conversation_id: str, turn_id: str, user_id: Any, body: Mapping[str, Any], *,
        request_started_at: float, execution_clock: ExecutionClock | None = None, principal=None,
    ) -> CommandOutcome:
        from .usage_recovery import confirmed_recovery, prepare_usage_recovery
        plan = prepare_usage_recovery(conversation_id, turn_id, user_id)
        config, projection = confirmed_recovery(plan, body, now=request_started_at)
        return self.create_turn(
            conversation_id, user_id,
            {"commandId": body["commandId"], "config": config, "inputTurn": projection,
             "laneId": plan.source["laneId"], "parentTurnId": turn_id, "requireParentIsLaneTail": True},
            request_started_at=request_started_at, execution_clock=execution_clock,
            principal=principal, trusted_usage_recovery_revision=plan.source["projectionRevision"],
        )

    def _retain_accepted_attachments(self, projection: Any, user_id: Any) -> None:
        if self._retain_attachments is None or not isinstance(projection, Mapping):
            return
        try:
            self._retain_attachments(projection, user_id)
        except Exception as exc:
            logger.warning("Attachment retention lagged accepted turn: %s", exc, exc_info=True)

    def activate_queued_turn(
        self, conversation_id: str, user_id: Any, queue_id: str, *,
        config: Mapping[str, Any], request_data: Mapping[str, Any],
    ) -> CommandOutcome:
        result = activate_queued_turn_pair(conversation_id, queue_id, user_id=user_id)
        self._start_accepted_attempt(result, user_id, config, request_data, abort_after_ts=None)
        return self._finish_turn_ack(result, conversation_id, user_id)

    def recover_dispatchable_attempts(self, *, created_before_ms: int, limit: int = 8) -> dict[str, int]:
        rows = list_dispatchable_attempts(created_before_ms=created_before_ms, limit=limit)
        from lib.project_dispatch.repository import ProjectDispatchError, transient_dispatch_failure
        from lib.storage.errors import StorageError, is_transient_storage_error
        recovered = settled_failed = 0
        for row in rows:
            try:
                parsed = _cmd("parse_dispatchable_attempt_row",
                              row=_enc(dict(row)) if isinstance(row, Mapping) else row)
            except ValueError as err:
                raise RuntimeError(str(err)) from None
            turn, attempt = parsed["turn"], parsed["attempt"]
            runtime_config = {k: v for k, v in row["config"].items()
                              if k != ATTEMPT_DISPATCH_REQUEST_STARTED_AT_MS_CONFIG_KEY}
            user_id, abort_after_ts = int(parsed["userId"]), float(parsed["abortAfterTs"])
            accepted = {"_needsStart": True, "turn": turn, "attempt": attempt}
            try:
                if self._was_aborted_after(turn["conversationId"], user_id, abort_after_ts):
                    abort_attempt(attempt["attemptId"], user_id=user_id, withdraw_dispatch=False)
                    continue
                _bind_accepted_dispatch(accepted, user_id, recovered_config=runtime_config)
            except (PermissionError, ProjectDispatchError) as error:
                if not transient_dispatch_failure(error):
                    settled_failed += int(get_attempt(attempt["attemptId"], user_id=user_id)["status"] == "failed")
                continue
            except StorageError as error:
                if not is_transient_storage_error(error):
                    raise
                continue
            try:
                self._start_accepted_attempt(accepted, user_id, runtime_config, {}, abort_after_ts=abort_after_ts)
            except AttemptStartFailure:
                settled_failed += 1
                continue
            task_id = str(get_attempt(str(attempt.get("attemptId") or ""), user_id=user_id).get("taskId") or "")
            if task_id and not task_id.startswith("@dispatching:"):
                recovered += 1
        return {"examined": len(rows), "recovered": recovered, "settledFailed": settled_failed}

    def append_settled_turn(self, conversation_id: str, user_id: Any, body: Mapping[str, Any]) -> CommandOutcome:
        res = _cmd("normalize_append_settled_turn", data=_enc(dict(body)),
                   reserved_keys=_RESERVED_KEYS_SORTED, private_setting_keys=_PRIVATE_SETTINGS_SORTED)
        if not res["ok"]:
            raise BadRequest(res["message"], field=res["field"])
        norm = res["result"]
        result = append_settled_turn(
            conversation_id, command_id=norm["commandId"], actor=norm["actor"],
            projection=norm["projection"], user_id=user_id, kind=norm["kind"], status=norm["status"],
            settlement=norm["settlement"], created_at=norm["createdAt"], lane_id=norm["laneId"],
            run_id=norm["runId"], conversation_defaults=norm["conversationDefaults"],
        )
        self._retain_accepted_attachments(body.get("projection"), user_id)
        result["conversationId"] = conversation_id
        return CommandOutcome(_public_result(result))

    def resume_turn(
        self, conversation_id: str, turn_id: str, user_id: Any, body: Mapping[str, Any], *,
        request_started_at: float, execution_clock: ExecutionClock | None = None,
        principal=None, trusted_dispatch=None,
    ) -> CommandOutcome:
        return self.create_attempt(
            conversation_id, turn_id, user_id, body,
            request_started_at=request_started_at, execution_clock=execution_clock,
            principal=principal, trusted_dispatch=trusted_dispatch,
        )

    def create_attempt(
        self, conversation_id: str, turn_id: str, user_id: Any, body: Mapping[str, Any], *,
        request_started_at: float, execution_clock: ExecutionClock | None = None,
        principal=None, trusted_dispatch=None, owner_request: bool = False,
    ) -> CommandOutcome:
        from lib.human_gate_contract import MAX_HUMAN_GATE_RESPONSE_LENGTH, require_human_gate_request_id
        data = dict(body)
        probe = {
            k: _enc(data.get(k))
            for k in ("commandId", "operation", "expectedProjectionRevision",
                      "discardLaterTurnIds", "guidanceId", "humanResponse")
            if k in data
        }
        if "config" in data:
            probe["config"] = {} if isinstance(data["config"], Mapping) else _enc(data["config"])
        v = _cmd("validate_create_attempt_request", data=probe,
                 owner_request=bool(owner_request), max_live_response_len=MAX_HUMAN_GATE_RESPONSE_LENGTH)
        if not v["ok"]:
            raise BadRequest(v["message"], field=v["field"])
        req = v["result"]
        command_id, operation, expected = req["commandId"], req["operation"], data["expectedProjectionRevision"]
        if req["mode"] == "live_guidance":
            try:
                guidance_id = require_human_gate_request_id(data["guidanceId"], field="guidanceId")
            except ValueError as exc:
                raise BadRequest(str(exc), field="guidanceId") from exc
            if not req["humanResponseValid"]:
                raise BadRequest("Invalid live humanResponse", field="humanResponse")
            response = data["humanResponse"]
            from lib.turn_lifecycle import accept_live_guidance_answer
            result = accept_live_guidance_answer(
                conversation_id, turn_id, guidance_id=guidance_id, response=response,
                command_id=command_id, expected_projection_revision=int(expected), user_id=user_id,
            )
            try:
                from lib.tasks_pkg.human_guidance import resolve_human_guidance
                resolve_human_guidance(guidance_id, response, owner_user_id=user_id, durably_accepted=True)
            except Exception:
                logger.warning("Durable guidance accepted; waiter wake failed", exc_info=True)
            result["attempt"] = get_attempt(result["turn"]["currentAttemptId"], user_id=user_id)
            result["conversationId"] = conversation_id
            result.setdefault("idempotentReplay", False)
            result["streamCursor"] = int(result["attempt"].get("lastEventSeq") or 0)
            return CommandOutcome(_public_result(result))

        _refuse_turn_after_shutdown_quiesce()
        discard_later_turn_ids, human_response = req["discardLaterTurnIds"], data.get("humanResponse")
        if trusted_dispatch is None:
            trusted_dispatch = _worker_turn_binding(conversation_id, turn_id, user_id)
            if trusted_dispatch is not None:
                from lib.identity import PrincipalContext
                if principal is None or (isinstance(principal, PrincipalContext) and principal.kind == "user" and principal.owner_user_id == user_id):
                    principal = trusted_dispatch.principal
        config = {k: v for k, v in (data.get("config") or {}).items()
                  if k not in ("_goalRecoverySourceRunId", "_goalRecoveryAbortAfterTs")}
        from lib.tasks_pkg.plan_mode import normalize_interaction_mode_runtime_config
        normalized_cfg = normalize_interaction_mode_runtime_config(config)
        if trusted_dispatch is not None:
            from lib.project_dispatch.admission import TrustedDispatch
            if not isinstance(trusted_dispatch, TrustedDispatch):
                raise PermissionError("Project dispatch requires internal validated admission")
            config = trusted_dispatch.capture(normalized_cfg, user_id, principal, conversation_id)
            _refuse_scheduled_execution_identity(config)
        else:
            config = _capture_task_principal_tenant(normalized_cfg, user_id, principal)
        from lib.conversation_sync.workspace import resolve_workspace_config
        config = resolve_workspace_config(config, conversation_id, user_id)
        config.pop(ATTEMPT_DISPATCH_REQUEST_STARTED_AT_MS_CONFIG_KEY, None)
        config.pop(DEFERRED_INPUT_TRANSLATION_CONFIG_KEY, None)
        from lib.conv_config import resolve_auto_translate
        if resolve_auto_translate(config):
            config[DEFERRED_INPUT_TRANSLATION_CONFIG_KEY] = True
        if operation in _RESUME_MODEL_SWITCH_OPERATIONS:
            switch_from = _resume_model_switch_from(conversation_id, turn_id, user_id, str(config.get("model") or "").strip())
            if switch_from:
                config[RESUME_MODEL_SWITCH_FROM_CONFIG_KEY] = switch_from
        input_update = data.get("inputUpdate")
        if isinstance(input_update, Mapping):
            input_update = _without_client_plan_authority(input_update)
        if operation == "answer_guidance":
            answer_turn = get_turn(conversation_id, turn_id, user_id=user_id)
            accepted_answer = None
            current_attempt_id = answer_turn.get("currentAttemptId")
            if current_attempt_id:
                cur = get_attempt(str(current_attempt_id), user_id=user_id, include_execution_config=True)
                if cur.get("commandId") == command_id and cur.get("operation") == "answer_guidance":
                    accepted_answer = (cur.get("config") or {}).get("_humanGuidanceAnswer")
            ag = _cmd("validate_answer_guidance_turn", answer_turn=_enc(dict(answer_turn)),
                      accepted_answer=_enc(dict(accepted_answer)) if isinstance(accepted_answer, Mapping) else None,
                      human_response=human_response)
            if not ag["ok"]:
                raise BadRequest(ag["message"], field=ag["field"])
            if ag["result"]["needsChoiceCheck"]:
                from lib.human_gate_contract import require_declared_choice_response
                gid = ag["result"]["answer"]["guidanceId"]
                for q_round in (answer_turn.get("projection") or {}).get("toolRounds") or []:
                    if isinstance(q_round, Mapping) and q_round.get("guidanceId") == gid:
                        require_declared_choice_response(q_round, human_response)
                        break
            config["_humanGuidanceAnswer"] = ag["result"]["answer"]
        from lib.acceptance.continuity import review_source
        from lib.conversation_sync.execution_identity import REVIEW_SOURCE_CONFIG_KEY
        from lib.identity import PrincipalContext
        review_principal = principal or PrincipalContext.user(subject_id=f"user:{user_id}", owner_user_id=user_id)
        source = review_source(get_turn(conversation_id, turn_id, user_id=user_id), review_principal)
        if source is not None:
            config[REVIEW_SOURCE_CONFIG_KEY] = source
        result = create_attempt(
            conversation_id, turn_id, command_id=command_id, operation=operation,
            expected_projection_revision=int(expected),
            config=_durable_dispatch_config(config, request_started_at),
            resume_anchor=data.get("resumeAnchor"), input_update=input_update,
            expected_input_projection_revision=data.get("expectedInputProjectionRevision"),
            discard_later_turn_ids=discard_later_turn_ids, user_id=user_id,
        )
        _bind_accepted_dispatch(result, user_id, trusted_dispatch=trusted_dispatch)
        try:
            self._start_accepted_attempt(result, user_id, config, data,
                                         abort_after_ts=request_started_at, execution_clock=execution_clock)
        except BaseException:
            if trusted_dispatch is not None:
                trusted_dispatch.checked()
            raise
        return self._finish_turn_ack(result, conversation_id, user_id, turn_id=turn_id)

    def execute_plan(
        self, conversation_id: str, turn_id: str, user_id: Any, body: Mapping[str, Any], *,
        request_started_at: float, execution_clock: ExecutionClock | None = None, principal=None,
    ) -> CommandOutcome:
        data = dict(body)
        req_res = _cmd("validate_execute_plan_request", data=_enc(data))
        if not req_res["ok"]:
            raise BadRequest(req_res["message"], field=req_res["field"])
        req = req_res["result"]
        source = get_turn(conversation_id, turn_id, user_id=user_id)
        src_res = _cmd("validate_execute_plan_source", source=_enc(dict(source)),
                       expected_revision=int(req["expectedProjectionRevision"]), expected_plan_id=req["planId"])
        if not src_res["ok"]:
            if src_res["kind"].startswith("conflict:"):
                raise LifecycleConflict(src_res["kind"].split(":", 1)[1], src_res["message"], source)
            raise BadRequest(src_res["message"])
        src = src_res["result"]
        handoff = plan_execution_document({
            "planText": src["planText"], "sourceTurnId": turn_id,
            "sourceProjectionRevision": int(src["sourceRevision"]), "contextMode": req["contextMode"],
        })
        if handoff is None or handoff.get("planId") != src["planId"]:
            raise ValueError("turn has an invalid proposed plan")
        config = _cmd("prepare_execute_plan_config",
                      config=_enc(_capture_task_principal_tenant(dict(data.get("config") or {}), user_id, principal)))
        result = create_turn_pair(
            conversation_id, command_id=req["commandId"],
            input_projection={"content": "", "planExecution": handoff},
            config=_durable_dispatch_config(config, request_started_at),
            lane_id=str(source.get("laneId") or "main"), parent_turn_id=turn_id,
            kind="plan_execution_result", output_actor="assistant", user_id=user_id,
            input_actor="human", input_kind="plan_execution", require_parent_is_lane_tail=True,
            conversation_defaults={"settings": {"planMode": False, "autopilotEnabled": False, "activeFlow": "", "imageGenMode": False}},
            dispatch_mode=CONVERSATION_EXECUTOR_DISPATCH_MODE,
        )
        self._start_accepted_attempt(result, user_id, config, data,
                                     abort_after_ts=request_started_at, execution_clock=execution_clock)
        return self._finish_turn_ack(result, conversation_id, user_id)

    def update_turn(self, conversation_id: str, turn_id: str, user_id: Any, body: Mapping[str, Any]) -> CommandOutcome:
        v = _cmd("validate_update_turn_request", body={
            "expectedProjectionRevision": _enc(body.get("expectedProjectionRevision")),
            "projection": {} if isinstance(body.get("projection"), Mapping) else _enc(body.get("projection")),
        }, current_projection=None)
        if not v["ok"]:
            raise BadRequest(v["message"], field=v["field"])
        current = get_turn(conversation_id, turn_id, user_id=user_id)
        authority = public_turn_with_stable_segments(current)
        safe_projection = _without_client_plan_authority(projection_with_restored_browser_evidence(
            body["projection"], authority.get("projection") if isinstance(authority, Mapping) else None,
        ))
        current_projection = current.get("projection") or {}
        preserved = _cmd("validate_update_turn_request",
                         body={"expectedProjectionRevision": 1, "projection": {}},
                         current_projection=_enc(dict(current_projection)) if isinstance(current_projection, Mapping) else None)
        safe_projection.update(preserved["result"]["preservedPlanFields"])
        safe_projection = projection_with_committed_steer_authors(safe_projection, current_projection)
        return CommandOutcome(_public_result(update_turn_projection(
            conversation_id, turn_id, projection=safe_projection,
            expected_projection_revision=int(body["expectedProjectionRevision"]), user_id=user_id,
        )))

    def mutate_turn_file_changes(
        self, conversation_id: str, turn_id: str, user_id: Any, body: Mapping[str, Any], *, operation: str,
    ) -> CommandOutcome:
        if operation not in {"undo", "redo"}:
            raise ValueError("invalid file changes operation")
        if self._mutate_file_changes is None:
            raise RuntimeError("file changes command gateway is unavailable")
        command_id, expected = str(body.get("commandId") or ""), body.get("expectedProjectionRevision")
        if not command_id:
            raise BadRequest("commandId required", field="commandId")
        if expected is None:
            raise BadRequest("expectedProjectionRevision required", field="expectedProjectionRevision")
        turn = get_turn(conversation_id, turn_id, user_id=user_id)
        raw_block = (turn.get("projection") or {}).get("fileChanges")
        from lib.conversation_sync.file_change_policy import local_undo_available
        local_undo_ok = bool(
            isinstance(raw_block, Mapping) and raw_block.get("files")
            and local_undo_available(raw_block["files"], truncated=raw_block.get("truncated", False))
        )
        res = _cmd("plan_file_changes_transition", operation=operation, command_id=command_id,
                   turn=_enc(dict(turn)), local_undo_ok=local_undo_ok)
        if not res["ok"]:
            raise BadRequest(res["message"])
        plan = res["plan"]
        if plan["action"] == "idempotent_replay":
            return CommandOutcome({
                "turn": turn, "conversationRevision": get_conversation_revision(conversation_id, user_id=user_id),
                "idempotentReplay": True, **({"effect": plan["effect"]} if plan["effect"] else {}),
            })
        if plan["needsPendingWrite"]:
            update_turn_projection(conversation_id, turn_id, projection=plan["pendingProjection"],
                                   expected_projection_revision=int(expected), user_id=user_id)
        task_id = plan["blockTaskId"] or (
            str(get_attempt(str(turn["currentAttemptId"]), user_id=user_id).get("taskId") or "")
            if turn.get("currentAttemptId") else ""
        )
        if not task_id:
            self._settle_file_changes_projection(conversation_id, turn_id, user_id=user_id, command_id=command_id,
                                                 state=plan["sourceState"], error="The turn has no executor task identity.")
            raise BadRequest("turn has no executor task identity")
        try:
            effect = dict(self._mutate_file_changes(operation, task_id, conversation_id, user_id))
            if effect.get("ok") is False:
                raise BadRequest(str(effect.get("error") or "file operation failed"))
        except Exception as exc:
            try:
                self._settle_file_changes_projection(conversation_id, turn_id, user_id=user_id, command_id=command_id,
                                                     state=plan["sourceState"], error=str(exc))
            except Exception:
                logger.warning("Could not settle failed file command turn=%s command=%s", turn_id, command_id, exc_info=True)
            raise
        result = self._settle_file_changes_projection(conversation_id, turn_id, user_id=user_id, command_id=command_id,
                                                      state=plan["targetState"], effect=effect)
        result["effect"] = effect
        return CommandOutcome(_public_result(result))

    @staticmethod
    def _settle_file_changes_projection(
        conversation_id: str, turn_id: str, *, user_id: Any, command_id: str,
        state: str, effect: Mapping[str, Any] | None = None, error: Any = None,
    ) -> dict[str, Any]:
        last_conflict: LifecycleConflict | None = None
        for _ in range(3):
            current = get_turn(conversation_id, turn_id, user_id=user_id)
            merged = _cmd("merge_file_changes_settlement", current=_enc(dict(current)), command_id=command_id,
                          state=state, effect=_enc(dict(effect)) if effect is not None else None, error=_enc(error))
            if not merged["ok"]:
                raise LifecycleConflict("stale_projection", merged["message"], current)
            try:
                return update_turn_projection(
                    conversation_id, turn_id, projection=merged["projection"],
                    expected_projection_revision=int(current.get("projectionRevision") or 0), user_id=user_id,
                )
            except LifecycleConflict as exc:
                if exc.code != "stale_projection":
                    raise
                last_conflict = exc
        raise last_conflict or LifecycleConflict("stale_projection", "Could not settle file command")

    def create_lane(self, conversation_id: str, turn_id: str, user_id: Any, body: Mapping[str, Any]) -> CommandOutcome:
        expected = body.get("expectedProjectionRevision")
        if expected is None:
            raise BadRequest("expectedProjectionRevision required", field="expectedProjectionRevision")
        return CommandOutcome(_public_result(create_branch_lane(
            conversation_id, turn_id, title=str(body.get("title") or "Branch"),
            anchor_text=str(body.get("anchorText") or ""), parent_selection=str(body.get("parentSelection") or ""),
            kind=str(body.get("kind") or "branch"), expected_projection_revision=int(expected), user_id=user_id,
        )))

    def delete_lane(self, conversation_id: str, turn_id: str, lane_id: str, user_id: Any) -> CommandOutcome:
        return CommandOutcome(_public_result(delete_branch_lane(conversation_id, turn_id, lane_id, user_id=user_id)))

    def delete_turns(self, conversation_id: str, user_id: Any, body: Mapping[str, Any]) -> CommandOutcome:
        return CommandOutcome(_public_result(delete_turns(conversation_id, list(body.get("turnIds") or []), user_id=user_id)))

    def abort_attempt(self, attempt_id: str, user_id: Any) -> CommandOutcome:
        return CommandOutcome(dict(abort_attempt(attempt_id, user_id=user_id) or {}), notify_legacy_clients=False)

    def abort_project_attempt(self, attempt_id: str, user_id: Any, *, provenance: str = "") -> CommandOutcome:
        from lib.turn_verdict import DISPATCH_GRANT_REVOKED
        return CommandOutcome(dict(abort_attempt(
            attempt_id, user_id=user_id, withdraw_dispatch=False, abort_reason=DISPATCH_GRANT_REVOKED, abort_detail=provenance,
        ) or {}), notify_legacy_clients=False)

    def hold_project_attempt(self, attempt_id: str, user_id: Any, *, provenance: str = "") -> CommandOutcome:
        from lib.turn_verdict import LEAD_HOLD
        return CommandOutcome(dict(abort_attempt(
            attempt_id, user_id=user_id, withdraw_dispatch=False, abort_reason=LEAD_HOLD, abort_detail=provenance,
        ) or {}), notify_legacy_clients=False)

    def record_perception(self, conversation_id: str, turn_id: str, user_id: Any, body: Mapping[str, Any]) -> CommandOutcome:
        return CommandOutcome(_public_result(record_turn_perception(
            conversation_id, turn_id, attempt_id=str(body.get("attemptId") or ""), observation=body, user_id=user_id,
        ) or {}), notify_legacy_clients=False)

    def _start_accepted_attempt(
        self, result: dict[str, Any], user_id: Any, request_config: Mapping[str, Any],
        request_data: Mapping[str, Any], *, abort_after_ts: float | None, execution_clock: ExecutionClock | None = None,
    ) -> None:
        if not result.get("_needsStart"):
            return
        attempt_id = str((result.get("attempt") or {}).get("attemptId") or "")
        if not attempt_id:
            raise RuntimeError("Accepted attempt is missing its identity")
        if request_config.get("_goalRecoverySourceRunId") and request_config.get("_goalRecoveryAbortAfterTs"):
            abort_after_ts = min(abort_after_ts or time.time(), float(request_config["_goalRecoveryAbortAfterTs"]))
        if self._start_task is None:
            if abort_after_ts is not None and self._was_aborted_after(str(result["turn"]["conversationId"]), user_id, abort_after_ts):
                abort_attempt(attempt_id, user_id=user_id, withdraw_dispatch=False)
                return
            from lib.conversation_sync.worker_dispatch import dispatch_accepted_attempt
            dispatch_accepted_attempt(attempt_id, user_id=user_id)
            return
        with attempt_dispatch_lock(attempt_id):
            self._start_accepted_attempt_serialized(
                result, user_id, request_config, request_data,
                abort_after_ts=abort_after_ts, execution_clock=execution_clock,
            )

    def _start_accepted_attempt_serialized(
        self, result: dict[str, Any], user_id: Any, request_config: Mapping[str, Any],
        request_data: Mapping[str, Any], *, abort_after_ts: float | None, execution_clock: ExecutionClock | None = None,
    ) -> None:
        turn, attempt = result["turn"], result["attempt"]
        if not claim_attempt_start(attempt["attemptId"], user_id=user_id):
            return
        config, bound_task_id = dict(request_config), None

        def bind_registered_task(task_id: str) -> None:
            nonlocal bound_task_id
            normalized = str(task_id or "")
            if not normalized:
                raise RuntimeError("Executor registered an empty task id")
            if bound_task_id is not None:
                if bound_task_id != normalized:
                    raise RuntimeError("Executor registered two task identities")
                return
            if bind_task(attempt["attemptId"], normalized, user_id=user_id) is None:
                from lib.conversation_sync.dispatch_contract import AttemptDispatchCancelled
                latest = get_attempt(attempt["attemptId"], user_id=user_id)
                if latest and latest.get("status") == "interrupted":
                    raise AttemptDispatchCancelled("Attempt cancelled before task binding")
                raise RuntimeError("Accepted attempt disappeared before task binding")
            bound_task_id = normalized

        try:
            config = restore_accepted_attempt_config(turn, attempt, user_id=user_id)
            task_id, error_response = self._start_task(
                turn["conversationId"], config, request_data, abort_after_ts, bind_registered_task,
                **({"execution_clock": execution_clock} if execution_clock is not None else {}),
            )
        except Exception as exc:
            from lib.conversation_sync.dispatch_contract import AttemptDispatchCancelled
            if isinstance(exc, AttemptDispatchCancelled):
                return
            logger.exception("Attempt %s executor startup raised before task binding", str(attempt["attemptId"]))
            envelope = executor_start_error_envelope(exc, config)
            self._fail_attempt_start(attempt, user_id, envelope)
            raise AttemptStartFailure(get_turn(turn["conversationId"], turn["turnId"], user_id=user_id), envelope) from exc
        if error_response is not None or bound_task_id != str(task_id or ""):
            self._fail_attempt_start(attempt, user_id)
            raise AttemptStartFailure(get_turn(turn["conversationId"], turn["turnId"], user_id=user_id))

    @staticmethod
    def _fail_attempt_start(attempt: Mapping[str, Any], user_id: Any, envelope: Mapping[str, Any] | None = None) -> None:
        fail_start(attempt["attemptId"], dict(envelope) if envelope is not None else attempt_start_error_envelope(), user_id=user_id)

    def _deliver_while_running(
        self, conversation_id: str, user_id: Any, data: Mapping[str, Any], config: Mapping[str, Any],
        input_projection: Any, raw_message: Any, conflict: LifecycleConflict, *,
        output_actor: str, output_kind: str, conversation_defaults: Mapping[str, Any] | None,
        request_started_at: float, trusted_goal_objective: str | None = None,
    ) -> dict[str, Any] | None:
        from lib.turn_initiation import STEER_BLOCK_PREFIX, steer_author
        prep = _cmd(
            "prepare_deliver_while_running",
            data={"injectMode": _enc(data.get("injectMode")), "commandId": _enc(data.get("commandId"))},
            input_projection=_enc(input_projection), raw_message=_enc(raw_message),
            conflict_turn=_enc(dict(conflict.turn)) if isinstance(conflict.turn, Mapping) else None,
            steer_block_prefix=STEER_BLOCK_PREFIX,
        )
        if not prep["active"]:
            return None
        steer_fallback_reason = prep["preFallbackReason"]
        user_message = dict(input_projection) if isinstance(input_projection, Mapping) else None
        if prep["injectMode"] == "steer":
            from lib.agent_inbox import enqueue_after_durable_commit
            from lib.agent_inbox._steer_preview import steer_preview_images
            from lib.tasks_pkg.committed_steers import executes_attempt_here
            steer_text, command_id, block_id, attempt_id = (
                prep["steerText"], prep["commandId"], prep["blockId"], prep["attemptId"],
            )
            steer_images = steer_preview_images({"_user_msg": user_message or {}})
            author = steer_author(user_message or {"content": steer_text}, actor=str(data.get("inputActor") or "human"))
            committed, already_committed, reused = None, bool(prep["alreadyCommitted"]), False
            if not steer_fallback_reason:
                def _commit():
                    return commit_user_steer(conversation_id, attempt_id, command_id=command_id,
                                             text=steer_text, user_id=user_id, images=steer_images or None, author=author)
                try:
                    if not executes_attempt_here(attempt_id, user_id=user_id):
                        receipt = _commit()
                        if isinstance(receipt, Mapping):
                            committed = dict(receipt)
                            logger.info("Conversation %s steer %s committed for remote attempt %s",
                                        conversation_id, command_id, attempt_id)
                        else:
                            steer_fallback_reason = "commit_not_persisted"
                    else:
                        enqueued, committed_value = enqueue_after_durable_commit(
                            conversation_id, steer_text, _commit, priority="next", mode="user-steer",
                            extra={"injectionId": command_id, "blockId": block_id, "steerAuthor": author,
                                   "_user_msg": user_message or {"role": "user", "content": steer_text},
                                   "config": dict(config)},
                        )
                        if enqueued and isinstance(committed_value, Mapping):
                            committed = dict(committed_value)
                        else:
                            steer_fallback_reason = "inbox_tombstoned" if not enqueued else "commit_not_persisted"
                except LifecycleConflict as exc:
                    if exc.code == "command_reused":
                        reused = True
                    else:
                        steer_fallback_reason = "steer_window_closed"
                except LifecycleNotFound:
                    steer_fallback_reason = "attempt_gone"
            if committed is not None:
                from lib.storage.errors import StorageError
                try:
                    committed = hydrate_user_steer(conversation_id, committed, user_id=user_id)
                except (StorageError, LifecycleNotFound):
                    logger.warning("Committed steer presentation unavailable conv=%s", conversation_id)
                return {
                    "steered": True, **({"idempotentReplay": True} if already_committed else {}),
                    "injectionId": committed.get("injectionId") or command_id,
                    "blockId": committed.get("blockId"), "conversationId": conversation_id,
                    "conversationRevision": committed["conversationRevision"],
                    **({"latestTurn": committed["turn"]} if committed.get("turn") is not None else {}),
                }
            if reused and not already_committed:
                already_committed = _earlier_turn_holds_steer(
                    conversation_id, str(data.get("laneId") or "main"), block_id, live_turn=conflict.turn, user_id=user_id,
                )
                if not already_committed:
                    steer_fallback_reason = "steer_record_gone"
            if already_committed and steer_fallback_reason != "attempt_gone":
                return {
                    "steered": True, "idempotentReplay": True, "injectionId": command_id,
                    "blockId": block_id, "conversationId": conversation_id,
                    "conversationRevision": get_conversation_revision(conversation_id, user_id=user_id),
                }
            logger.info("Conversation %s steer unavailable (%s); using durable queue",
                        conversation_id, steer_fallback_reason or "unknown")

        from lib.message_queue import KIND_GOAL_CONTINUATION, KIND_REAL
        queue_binding = _cmd(
            "build_queue_binding_payload", raw_message=_enc(raw_message),
            input_projection=_enc(input_projection), steer_fallback_reason=steer_fallback_reason,
            trusted_goal_objective=bool(trusted_goal_objective),
            kind_goal=KIND_GOAL_CONTINUATION, kind_real=KIND_REAL,
            queue_id=str(uuid.uuid4()), now_ms=int(time.time() * 1000),
        )
        queued_result = create_turn_pair(
            conversation_id, command_id=str(data.get("commandId") or ""),
            input_projection=input_projection, config=_durable_dispatch_config(config, request_started_at),
            lane_id=str(data.get("laneId") or "main"), parent_turn_id=data.get("parentTurnId"),
            kind=output_kind, output_actor=output_actor, run_id=str(data.get("runId") or ""),
            user_id=user_id, input_actor=str(data.get("inputActor") or "human"),
            input_kind=str(data.get("inputKind") or "input"),
            conversation_defaults=dict(conversation_defaults) if conversation_defaults else None,
            dispatch_mode=CONVERSATION_EXECUTOR_DISPATCH_MODE,
            input_presentation_id=f"{data['commandId']}:input", output_presentation_id=f"{data['commandId']}:output",
            queue_binding=queue_binding,
        )
        queued_result.update(conversationId=conversation_id, latestTurn=conflict.turn)
        if steer_fallback_reason:
            queued_result["steerFallback"] = True
        return _public_result(queued_result)


def _answer_guidance_anchor(turn: Mapping[str, Any]) -> Mapping[str, Any] | None:
    return _cmd("answer_guidance_anchor", turn=_enc(dict(turn)))


def _answer_guidance_executor_config(projection: Mapping[str, Any], human_answer: Any) -> dict[str, Any]:
    raw_rounds = projection.get("toolRounds")
    rounds = list(raw_rounds) if isinstance(raw_rounds, list) else []
    prefix = scan_replayable_tool_round_prefix(rounds)
    position = prefix.blocked_position
    gap_round = rounds[position] if position is not None and position < len(rounds) else None
    v = _cmd("validate_answer_guidance_gap_round", human_answer=_enc(human_answer),
             gap_round=_enc(dict(gap_round)) if isinstance(gap_round, Mapping) else None,
             blocked_position=position, blocked_reason=prefix.blocked_reason)
    from lib.human_gate_contract import require_declared_choice_response
    require_declared_choice_response(gap_round, v["response"])
    _, retained = checkpoint_retention_positions(rounds, prefix)
    completed = _cmd("build_answered_guidance_round", gap_round=_enc(dict(gap_round)),
                     guidance_id=v["guidanceId"], response=v["response"])
    return {
        "checkpointImages": projection.get("images") or [],
        "checkpointToolRounds": pair_announced_tool_calls([rounds[p] for p in retained] + [completed]),
    }


def _journal_resume_file_fields(turn: Mapping[str, Any], config: Mapping[str, Any]) -> dict[str, Any]:
    norm = _cmd("normalize_journal_resume_floor",
                turn={k: _enc(turn.get(k)) for k in ("createdAt", "conversationId")},
                config={k: _enc(config.get(k)) for k in ("projectPath", "projectPaths") if k in config})
    if not norm["active"]:
        return {}
    from lib.tasks_pkg.commit_round._derive import derive_round_modified_files
    files, _, _ = derive_round_modified_files(
        {"id": "", "convId": norm["conversationId"], "created_at": norm["floor"]},
        norm["projectPath"], norm["projectPaths"], recover_conversation_journal=True,
    )
    return {"checkpointModifiedFileList": files, "checkpointModifiedFiles": len(files)} if files else {}


def continue_retained_config(turn: Mapping[str, Any]) -> dict[str, Any]:
    return _resume_executor_config("continue", turn.get("projection") or {})


def _resume_executor_config(operation: str, projection: Mapping[str, Any], human_answer: Any = None) -> dict[str, Any]:
    if operation == "continue":
        config: dict[str, Any] = {"checkpointImages": projection.get("images") or []}
        tool_rounds = projection.get("toolRounds")
        if isinstance(tool_rounds, list) and tool_rounds:
            _, retained = checkpoint_retention_positions(tool_rounds, scan_replayable_tool_round_prefix(tool_rounds))
            if retained:
                config["checkpointToolRounds"] = pair_announced_tool_calls([tool_rounds[p] for p in retained])
    elif operation == "checkpoint_resume":
        config = {"checkpointToolRounds": pair_announced_tool_calls(projection.get("toolRounds") or []),
                  "checkpointImages": projection.get("images") or []}
    elif operation == "answer_guidance":
        config = _answer_guidance_executor_config(projection, human_answer)
    else:
        return {}
    carry_keys = ("modifiedFileList", "modifiedFiles", "modifiedFilesTruncated",
                  "todoState", "usage", "usageComplete", "apiRounds", "segments")
    config.update(_cmd(
        "resume_checkpoint_carry_fields",
        projection={k: _enc(projection[k]) for k in carry_keys if k in projection},
        rounds=[{"attemptId": r.get("attemptId")} if isinstance(r, Mapping) else {} for r in (config.get("checkpointToolRounds") or [])],
    ))
    return config


def _public_result(result: Mapping[str, Any]) -> dict[str, Any]:
    public = dict(result)
    public.pop("_needsStart", None)
    return public_value_with_stable_segments(public)


__all__ = [
    "AttemptStartFailure",
    "CommandOutcome",
    "ConversationTurnCommandService",
    "attempt_start_error_envelope",
    "continue_retained_config",
]
