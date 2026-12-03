"""Stateless application service for conversation turn commands."""

from __future__ import annotations

from collections.abc import Callable, Mapping
from dataclasses import dataclass
import time
from typing import Any
import uuid

from lib.agent_core.execution_clock import ExecutionClock
from lib.conversation_sync import _rust_bridge as _rb
from lib.conversation_sync.dispatch_contract import (
    ATTEMPT_DISPATCH_REQUEST_STARTED_AT_MS_CONFIG_KEY, CONVERSATION_EXECUTOR_DISPATCH_MODE,
    DEFERRED_INPUT_TRANSLATION_CONFIG_KEY, RESUME_MODEL_SWITCH_FROM_CONFIG_KEY,
)
from lib.conversation_sync.execution_identity import (
    RESERVED_EXECUTION_FIELDS, capture_execution_identity, restore_execution_identity, restore_manual_detect_admission,
)
from lib.conversation_sync.settings_policy import PRIVATE_CONVERSATION_SETTING_KEYS
from lib.error_envelope import BadRequest, make_envelope, task_start_failure_cause
from lib.llm.diagnostic_timing import timed_call
from lib.log import get_logger
from lib.observability import measure_task_startup
from lib.plan_contract import plan_execution_document
from lib.tool_results.tool_round_replay import (
    checkpoint_retention_positions, pair_announced_tool_calls, scan_replayable_tool_round_prefix,
)
from lib.translate.observability import observed_turn_command
from lib.turn_lifecycle import (
    LifecycleConflict, LifecycleNotFound, abort_attempt, activate_queued_turn_pair,
    append_settled_turn, attempt_dispatch_lock, bind_task, claim_attempt_start,
    commit_user_steer, create_attempt, create_branch_lane, create_turn_pair,
    delete_branch_lane, delete_turns, fail_start, get_attempt, get_conversation_revision,
    get_turn, hydrate_user_steer, lane_turns_newest_first, list_dispatchable_attempts,
    projection_with_committed_steer_authors, record_turn_perception, update_turn_projection,
)
from lib.turn_projection_segments import (
    projection_with_restored_browser_evidence, public_turn_with_stable_segments, public_value_with_stable_segments,
)

logger = get_logger(__name__)
_cmd, _enc, _pick = _rb.op("command_policy"), _rb.encode_for_validation, _rb.pick
_RESERVED_KEYS_SORTED, _PRIVATE_SETTINGS_SORTED = sorted(RESERVED_EXECUTION_FIELDS), sorted(PRIVATE_CONVERSATION_SETTING_KEYS)
RESTART_REPEATED_CALLS_KEY = "_restartRepeatedCallIds"


def _require_ok(res: Mapping[str, Any]) -> Any:
    if not res["ok"]:
        raise BadRequest(res["message"], field=res.get("field"))
    return res.get("result", res)


def _lane_busy(error: BaseException) -> bool:
    return isinstance(error, LifecycleConflict) and error.code == "lane_busy"


def _public_result(result: Mapping[str, Any]) -> dict[str, Any]:
    public = dict(result)
    public.pop("_needsStart", None)
    return public_value_with_stable_segments(public)


def _durable_dispatch_config(config: Mapping[str, Any], request_started_at: float) -> dict[str, Any]:
    return {**config, **_cmd("durable_dispatch_config", config={}, request_started_at=float(request_started_at))}


def _without_client_plan_authority(projection: Mapping[str, Any], *, allow_proposed_plan: bool = False) -> dict[str, Any]:
    return _rb.filter_mapping_keys(projection, op="command_policy", action="without_client_plan_authority",
                                   payload_key="projection", excluded_key="reserved_keys", excluded=_RESERVED_KEYS_SORTED,
                                   extra={"allow_proposed_plan": bool(allow_proposed_plan)})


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
            fail_start(attempt["attemptId"], attempt_start_error_envelope(error), user_id=user_id, only_if_unbound=True)
        raise


def _refuse_scheduled_execution_identity(config: Mapping[str, Any]) -> None:
    from lib.project_dispatch.admission import WORKSPACE_TASK_KEY
    from lib.tasks_pkg.spawn import task_identity_scheduled
    if (identity := str(config.get(WORKSPACE_TASK_KEY) or "")) and task_identity_scheduled(identity):
        raise LifecycleConflict("lane_busy", f"Execution {identity} has not finished in this process yet; its continuation can start once that attempt has exited.")


def _refuse_turn_after_shutdown_quiesce() -> None:
    from lib.tasks_pkg.manager import task_admission_closed
    if task_admission_closed():
        raise LifecycleConflict("lane_busy", "The server is stopping; this turn starts after the restart.")


def _admit_config(raw_config: Mapping[str, Any], conversation_id: str, user_id: Any, principal: Any, trusted_dispatch: Any = None) -> dict[str, Any]:
    from lib.conversation_sync.workspace import resolve_workspace_config
    from lib.tasks_pkg.plan_mode import normalize_interaction_mode_runtime_config
    normalized = normalize_interaction_mode_runtime_config(raw_config)
    if trusted_dispatch is not None:
        from lib.project_dispatch.admission import TrustedDispatch
        if not isinstance(trusted_dispatch, TrustedDispatch):
            raise PermissionError("Project dispatch requires internal validated admission")
        config = trusted_dispatch.capture(normalized, user_id, principal, conversation_id)
        _refuse_scheduled_execution_identity(config)
    else:
        config = capture_execution_identity(normalized, user_id, principal, issue_capabilities=True)
    return resolve_workspace_config(config, conversation_id, user_id)


def _worker_turn_binding(conversation_id: str, turn_id: str, user_id: Any):
    from lib.project_dispatch.admission import turn_dispatch
    from lib.project_dispatch.repository import ProjectDispatchError, transient_dispatch_failure
    turn = get_turn(conversation_id, turn_id, user_id=user_id, include_projection=False)
    current = turn.get("currentAttemptId")
    trusted = turn_dispatch(conversation_id, turn, get_attempt(current, user_id=user_id, include_execution_config=True).get("config"), user_id=user_id) if current else None
    if trusted is None:
        return None
    try:
        trusted.checked()
    except (ProjectDispatchError, PermissionError) as error:
        if transient_dispatch_failure(error):
            raise
        raise LifecycleConflict("worker_binding_refused",
                                f"This Worker conversation runs under its Coordinator assignment, which can no longer authorize a resume: {error}. Ask its Coordinator to continue or re-dispatch the work; a Continue here would run it outside its grant.",
                                turn) from error
    return trusted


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
    cause = task_start_failure_cause(error) if error is not None else None
    spec = _cmd("build_attempt_start_error_spec", cause_detail=cause["detail"] if cause else None,
                cause_hint=cause["hint"] if cause else None, raw_error=str(error) if error is not None else None)
    return make_envelope(spec["errorType"], **spec["kwargs"])


def executor_start_error_envelope(exc, config):
    from lib.model_routing.domain import ModelRoutingError
    from lib.tasks_pkg.external_runtime_bridge import ExternalRuntimeError
    if isinstance(exc, ExternalRuntimeError):
        return exc.to_envelope(model=str(config.get("model") or ""), context="turn-start")
    if isinstance(exc, ModelRoutingError):
        spec = _cmd("model_routing_error_envelope_spec", kind=str(getattr(exc, "kind", "") or ""), raw_error=str(exc), config=_pick(config, "model", "modelRef"))
        if spec["kind"] == "envelope":
            return make_envelope(spec["errorType"], **spec["kwargs"])
        env = attempt_start_error_envelope(exc)
        return dict(env, model=spec["model"]) if spec["model"] and not env.get("model") else env
    return attempt_start_error_envelope(exc)


def restore_accepted_attempt_config(turn, attempt, *, user_id, accepted_config=None):
    from lib.turn_verdict import PAUSE_SETTLEMENT_CAUSES
    operation = attempt["operation"]
    if accepted_config is None:
        accepted_config = get_attempt(attempt["attemptId"], user_id=user_id, include_execution_config=True).get("config")
    if not isinstance(accepted_config, Mapping):
        raise ValueError("Accepted attempt config must be an object")
    plan = _cmd("plan_restore_accepted_attempt", accepted_config=_pick(accepted_config, "_turnPrincipalTenantId"),
                turn=_pick(turn, "turnId", "actor", "kind", "settlement"), attempt=_pick(attempt, "attemptId", "operation", "conversationId", "turnId"),
                user_id=_enc(user_id), binding=None, pause_causes=sorted(PAUSE_SETTLEMENT_CAUSES),
                has_checkpoint_modified_file_list="checkpointModifiedFileList" in accepted_config)
    config = {k: v for k, v in accepted_config.items() if k != ATTEMPT_DISPATCH_REQUEST_STARTED_AT_MS_CONFIG_KEY}
    config.update(plan["stamped"], _turnOwnerUserId=user_id)
    principal, _ = restore_execution_identity(config)
    binding = restore_manual_detect_admission(config, principal, turn.get("conversationId"))
    if binding is not None and (attempt.get("conversationId"), attempt.get("turnId"), attempt.get("attemptId")) != binding:
        raise PermissionError("Detect command references a different accepted attempt")
    projection = _without_repeatable_restart_cut(operation, turn, turn.get("projection") or {}, config)
    config.update(_resume_executor_config(operation, projection, config.get("_humanGuidanceAnswer")))
    if plan["needsResumeDigest"]:
        from copy import deepcopy
        from lib.tasks_pkg.compaction._resume_projection import resume_background_digest, resume_execution_digest
        bg = deepcopy(projection.get("_bgCommandInjects") or [])
        config.update(_resumeExecutionDigest=resume_execution_digest(projection.get("content"), projection.get("thinking")),
                      _resumeBackgroundReceipts=bg, _resumeBackgroundDigest=resume_background_digest(bg))
    if plan["needsJournalFileCarry"] and "checkpointModifiedFileList" not in config:
        config.update(_journal_resume_file_fields(turn, config))
    return config


def _without_repeatable_restart_cut(operation, turn, projection, config):
    from lib.turn_verdict import PAUSE_SETTLEMENT_CAUSES
    if operation not in ("continue", "checkpoint_resume") or (turn.get("settlement") or {}).get("cause") not in PAUSE_SETTLEMENT_CAUSES:
        return projection
    from lib.conversation_sync.worker_recovery import isolated_worktree
    from lib.tools.restart_effect_class import repeatable_restart_cut_batch, without_positions
    rounds = projection.get("toolRounds")
    if not (batch := repeatable_restart_cut_batch(rounds, worktree=isolated_worktree({"config": config}))):
        return projection
    config[RESTART_REPEATED_CALLS_KEY] = [rounds[i]["toolCallId"] for i in batch]
    logger.info("[RestartResume] turn=%s replays without its cut batch: %s", turn.get("turnId"),
                ", ".join(f"{rounds[i].get('toolName')} {rounds[i]['toolCallId']}" for i in batch))
    return {**projection, "toolRounds": without_positions(rounds, batch)}


class ConversationTurnCommandService:
    """Apply command DTOs with explicit owner identity and injected gateways."""

    def __init__(
        self, *, build_user_message: Callable[..., Any], was_aborted_after: Callable[[str, Any, float], bool],
        start_task: Callable[..., tuple[str, Any]] | None = None,
        mutate_file_changes: Callable[[str, str, str, Any], Mapping[str, Any]] | None = None,
        retain_attachments: Callable[[Mapping[str, Any], Any], None] | None = None,
    ) -> None:
        self._build_user_message, self._was_aborted_after = build_user_message, was_aborted_after
        self._start_task, self._mutate_file_changes, self._retain_attachments = start_task, mutate_file_changes, retain_attachments

    def _finish_turn_ack(self, result: dict[str, Any], conversation_id: str, user_id: Any, *, turn_id: str | None = None, timed: bool = False) -> CommandOutcome:
        call = (lambda fn, *a, **kw: timed_call("acknowledgement_read", fn, *a, **kw)) if timed else (lambda fn, *a, **kw: fn(*a, **kw))
        result["turn"] = call(get_turn, conversation_id, turn_id or result["turn"]["turnId"], user_id=user_id)
        result["attempt"] = call(get_attempt, result["attempt"]["attemptId"], user_id=user_id)
        result["conversationRevision"] = call(get_conversation_revision, conversation_id, user_id=user_id)
        result["conversationId"] = conversation_id
        return CommandOutcome(_public_result(result))

    @observed_turn_command
    def create_turn(
        self, conversation_id: str, user_id: Any, body: Mapping[str, Any], *,
        request_started_at: float, execution_clock: ExecutionClock | None = None,
        principal=None, trusted_goal_objective: str | None = None, trusted_goal_recovery_source: str | None = None,
        trusted_goal_recovery_abort_after: float | None = None, trusted_review_source: tuple[str, str, str] | None = None,
        trusted_usage_recovery_revision: int | None = None, trusted_dispatch=None,
    ) -> CommandOutcome:
        _refuse_turn_after_shutdown_quiesce()
        data = dict(body)
        command_id = _require_ok(_cmd("validate_create_turn_input", data={
            "commandId": _enc(data.get("commandId")),
            "config": {"model": _enc(data["config"].get("model"))} if isinstance(data.get("config"), Mapping) else _enc(data.get("config")),
        }))["commandId"]
        from lib.tasks_pkg.plan_mode import interaction_mode_generated_turn_identity, normalize_interaction_mode_conversation_settings, plan_mode_enabled
        config = _admit_config(data.get("config") or {}, conversation_id, user_id, principal, trusted_dispatch)
        kept = set(_cmd("scrub_create_turn_config", config={k: True for k in config if isinstance(k, str)}))
        config = {k: v for k, v in config.items() if not isinstance(k, str) or k in kept}
        input_projection, raw_message, command_identity = data.get("inputTurn"), data.get("message"), {"conversation_id": conversation_id, "user_id": user_id}
        if input_projection is None and isinstance(raw_message, Mapping):
            with measure_task_startup("input_build", identity=command_identity):
                input_projection = self._build_user_message(raw_message, config, conversation_id, user_id)
            if _cmd("owes_input_translation_text", projection=_enc(dict(input_projection)) if isinstance(input_projection, Mapping) else None):
                from lib.conv_config import resolve_auto_translate
                if resolve_auto_translate(config):
                    config[DEFERRED_INPUT_TRANSLATION_CONFIG_KEY] = True
        if input_projection is None:
            input_projection = data.get("input", raw_message or "")
        if isinstance(input_projection, Mapping):
            input_projection = _without_client_plan_authority(input_projection)
            if trusted_usage_recovery_revision is None:
                input_projection.pop("usageRecovery", None)
            if trusted_goal_objective is None:
                input_projection.pop("_goalContinuation", None)
        is_plan_mode = bool(plan_mode_enabled(config))
        mode_actor, mode_kind = interaction_mode_generated_turn_identity(config) if is_plan_mode else (None, None)
        raw_defaults = data.get("conversation")
        p2 = _cmd(
            "plan_create_turn_phase2",
            data=_pick(data, "laneId", "parentTurnId", "runId", "inputActor", "inputKind", "actor", "kind", "requireParentIsLaneTail", "requireParentNotStopped"),
            config=_pick(config, "autopilot", "activeFlow", "imageGenMode", "delegateMode"),
            command_id=command_id, request_started_at=float(request_started_at),
            input_has_goal_continuation=isinstance(input_projection, Mapping) and input_projection.get("_goalContinuation") is True,
            trusted_goal_objective=trusted_goal_objective,
            trusted_goal_recovery_source=str(trusted_goal_recovery_source) if trusted_goal_recovery_source else None,
            trusted_goal_recovery_abort_after=float(trusted_goal_recovery_abort_after) if trusted_goal_recovery_abort_after is not None else None,
            trusted_review_source_present=trusted_review_source is not None,
            trusted_dispatch_grant_created_at=float(trusted_dispatch.validated()["grant"]["createdAt"]) if trusted_dispatch is not None else None,
            trusted_usage_recovery_revision=trusted_usage_recovery_revision,
            raw_defaults=_enc(dict(raw_defaults)) if isinstance(raw_defaults, Mapping) else None,
            raw_message={"text": str(raw_message.get("text") or "")} if isinstance(raw_message, Mapping) else None,
            plan_mode=is_plan_mode, private_setting_keys=_PRIVATE_SETTINGS_SORTED,
            output_actor_override=mode_actor, output_kind_override=mode_kind,
        )
        guards = p2["guards"]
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
            return CommandOutcome({"aborted": True, "conversationId": conversation_id, "conversationRevision": revision}, notify_legacy_clients=False)
        conversation_defaults, pair_kwargs = p2["conversationDefaults"], p2["pairKwargs"]
        if conversation_defaults is not None:
            conversation_defaults["settings"] = normalize_interaction_mode_conversation_settings(conversation_defaults["settings"])
            pair_kwargs["conversation_defaults"] = conversation_defaults
        if trusted_dispatch is not None:
            assignment = trusted_dispatch.validated()
            if assignment["execution"] is None and (assignment["request"].get("coordinatorWake") or {}).get("reason") == "results":
                from lib.project_dispatch.admission import repository_for
                from lib.project_dispatch.continuation import results_wake_observed
                pair_kwargs["expected_conversation_revision"] = get_conversation_revision(conversation_id, user_id=user_id)
                if results_wake_observed(repository_for(trusted_dispatch.binding), assignment):
                    raise LifecycleConflict("coordinator_results_observed", "A later Turn saw the results")
        try:
            with measure_task_startup("turn_persist", identity=command_identity, deferral=_lane_busy) as bind_identity:
                result = timed_call("turn_persist", create_turn_pair, conversation_id, input_projection=input_projection,
                                    config={**config, **p2["dispatchPatch"]}, user_id=user_id, **pair_kwargs)
                turn_identity = {"turn_id": result["turn"]["turnId"], "attempt_id": result["attempt"]["attemptId"]}
                bind_identity(turn_identity)
        except LifecycleConflict as exc:
            if exc.code != "lane_busy" or trusted_dispatch is not None or trusted_usage_recovery_revision is not None:
                raise
            delivered = self._deliver_while_running(
                conversation_id, user_id, data, config, input_projection, raw_message, exc,
                output_actor=p2["outputActor"], output_kind=p2["outputKind"], conversation_defaults=conversation_defaults,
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
            return self._finish_turn_ack(result, conversation_id, user_id, timed=True)

    def usage_recovery(self, conversation_id: str, turn_id: str, user_id: Any) -> CommandOutcome:
        from .usage_recovery import prepare_usage_recovery
        return CommandOutcome(prepare_usage_recovery(conversation_id, turn_id, user_id).preview, notify_legacy_clients=False)

    def recover_usage(self, conversation_id: str, turn_id: str, user_id: Any, body: Mapping[str, Any], *, request_started_at: float, execution_clock: ExecutionClock | None = None, principal=None) -> CommandOutcome:
        from .usage_recovery import confirmed_recovery, prepare_usage_recovery
        plan = prepare_usage_recovery(conversation_id, turn_id, user_id)
        config, projection = confirmed_recovery(plan, body, now=request_started_at)
        return self.create_turn(
            conversation_id, user_id, {"commandId": body["commandId"], "config": config, "inputTurn": projection,
                                       "laneId": plan.source["laneId"], "parentTurnId": turn_id, "requireParentIsLaneTail": True},
            request_started_at=request_started_at, execution_clock=execution_clock, principal=principal,
            trusted_usage_recovery_revision=plan.source["projectionRevision"],
        )

    def _retain_accepted_attachments(self, projection: Any, user_id: Any) -> None:
        if self._retain_attachments is None or not isinstance(projection, Mapping):
            return
        try:
            self._retain_attachments(projection, user_id)
        except Exception as exc:
            logger.warning("Attachment retention lagged accepted turn: %s", exc, exc_info=True)

    def activate_queued_turn(self, conversation_id: str, user_id: Any, queue_id: str, *, config: Mapping[str, Any], request_data: Mapping[str, Any]) -> CommandOutcome:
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
                parsed = _cmd("parse_dispatchable_attempt_row", row=_enc(dict(row)) if isinstance(row, Mapping) else row)
            except ValueError as err:
                raise RuntimeError(str(err)) from None
            turn, attempt, user_id, abort_after_ts = parsed["turn"], parsed["attempt"], int(parsed["userId"]), float(parsed["abortAfterTs"])
            runtime_config = {k: v for k, v in row["config"].items() if k != ATTEMPT_DISPATCH_REQUEST_STARTED_AT_MS_CONFIG_KEY}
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
            recovered += int(bool(task_id) and not task_id.startswith("@dispatching:"))
        return {"examined": len(rows), "recovered": recovered, "settledFailed": settled_failed}

    def append_settled_turn(self, conversation_id: str, user_id: Any, body: Mapping[str, Any]) -> CommandOutcome:
        norm = _require_ok(_cmd("normalize_append_settled_turn", data=_enc(dict(body)),
                                reserved_keys=_RESERVED_KEYS_SORTED, private_setting_keys=_PRIVATE_SETTINGS_SORTED))
        result = append_settled_turn(
            conversation_id, command_id=norm["commandId"], actor=norm["actor"], projection=norm["projection"],
            user_id=user_id, kind=norm["kind"], status=norm["status"], settlement=norm["settlement"],
            created_at=norm["createdAt"], lane_id=norm["laneId"], run_id=norm["runId"], conversation_defaults=norm["conversationDefaults"],
        )
        self._retain_accepted_attachments(body.get("projection"), user_id)
        result["conversationId"] = conversation_id
        return CommandOutcome(_public_result(result))

    def resume_turn(self, conversation_id: str, turn_id: str, user_id: Any, body: Mapping[str, Any], *, request_started_at: float, execution_clock: ExecutionClock | None = None, principal=None, trusted_dispatch=None) -> CommandOutcome:
        return self.create_attempt(conversation_id, turn_id, user_id, body, request_started_at=request_started_at, execution_clock=execution_clock, principal=principal, trusted_dispatch=trusted_dispatch)

    def create_attempt(
        self, conversation_id: str, turn_id: str, user_id: Any, body: Mapping[str, Any], *,
        request_started_at: float, execution_clock: ExecutionClock | None = None,
        principal=None, trusted_dispatch=None, owner_request: bool = False,
    ) -> CommandOutcome:
        from lib.human_gate_contract import MAX_HUMAN_GATE_RESPONSE_LENGTH, require_human_gate_request_id
        data = dict(body)
        probe = _pick(data, "commandId", "operation", "expectedProjectionRevision", "discardLaterTurnIds", "guidanceId", "humanResponse")
        if "config" in data:
            probe["config"] = {} if isinstance(data["config"], Mapping) else _enc(data["config"])
        req = _require_ok(_cmd("validate_create_attempt_request", data=probe, owner_request=bool(owner_request), max_live_response_len=MAX_HUMAN_GATE_RESPONSE_LENGTH))
        command_id, operation, expected = req["commandId"], req["operation"], data["expectedProjectionRevision"]
        if req["mode"] == "live_guidance":
            try:
                guidance_id = require_human_gate_request_id(data["guidanceId"], field="guidanceId")
            except ValueError as exc:
                raise BadRequest(str(exc), field="guidanceId") from exc
            if not req["humanResponseValid"]:
                raise BadRequest("Invalid live humanResponse", field="humanResponse")
            from lib.turn_lifecycle import accept_live_guidance_answer
            response = data["humanResponse"]
            result = accept_live_guidance_answer(conversation_id, turn_id, guidance_id=guidance_id, response=response, command_id=command_id, expected_projection_revision=int(expected), user_id=user_id)
            try:
                from lib.tasks_pkg.human_guidance import resolve_human_guidance
                resolve_human_guidance(guidance_id, response, owner_user_id=user_id, durably_accepted=True)
            except Exception:
                logger.warning("Durable guidance accepted; waiter wake failed", exc_info=True)
            result["attempt"] = get_attempt(result["turn"]["currentAttemptId"], user_id=user_id)
            result.update(conversationId=conversation_id, streamCursor=int(result["attempt"].get("lastEventSeq") or 0))
            result.setdefault("idempotentReplay", False)
            return CommandOutcome(_public_result(result))
        _refuse_turn_after_shutdown_quiesce()
        if trusted_dispatch is None and (trusted_dispatch := _worker_turn_binding(conversation_id, turn_id, user_id)) is not None:
            from lib.identity import PrincipalContext
            if principal is None or (isinstance(principal, PrincipalContext) and principal.kind == "user" and principal.owner_user_id == user_id):
                principal = trusted_dispatch.principal
        from lib.conv_config import resolve_auto_translate
        config = _admit_config({k: v for k, v in (data.get("config") or {}).items() if k not in ("_goalRecoverySourceRunId", "_goalRecoveryAbortAfterTs")}, conversation_id, user_id, principal, trusted_dispatch)
        for k in req["dropConfigKeys"]:
            config.pop(k, None)
        if resolve_auto_translate(config):
            config[DEFERRED_INPUT_TRANSLATION_CONFIG_KEY] = True
        if req["needsModelSwitch"] and (new_model := str(config.get("model") or "").strip()):
            if parent_id := str((get_turn(conversation_id, turn_id, user_id=user_id, include_projection=False) or {}).get("parentTurnId") or ""):
                parent = get_turn(conversation_id, parent_id, user_id=user_id) or {}
                if switch_from := _cmd("extract_resume_model_switch_from", parent_turn=_enc(dict(parent)) if isinstance(parent, Mapping) else None, new_model=new_model):
                    config[RESUME_MODEL_SWITCH_FROM_CONFIG_KEY] = switch_from
        input_update = _without_client_plan_authority(data["inputUpdate"]) if isinstance(data.get("inputUpdate"), Mapping) else data.get("inputUpdate")
        if req["needsAnswerGuidance"]:
            answer_turn = get_turn(conversation_id, turn_id, user_id=user_id)
            accepted_answer = None
            if cur_id := answer_turn.get("currentAttemptId"):
                cur = get_attempt(str(cur_id), user_id=user_id, include_execution_config=True)
                if cur.get("commandId") == command_id and cur.get("operation") == "answer_guidance":
                    accepted_answer = (cur.get("config") or {}).get("_humanGuidanceAnswer")
            ag = _require_ok(_cmd("validate_answer_guidance_turn", answer_turn=_enc(dict(answer_turn)),
                                  accepted_answer=_enc(dict(accepted_answer)) if isinstance(accepted_answer, Mapping) else None, human_response=data.get("humanResponse")))
            if ag["needsChoiceCheck"]:
                from lib.human_gate_contract import require_declared_choice_response
                for q_round in (answer_turn.get("projection") or {}).get("toolRounds") or []:
                    if isinstance(q_round, Mapping) and q_round.get("guidanceId") == ag["answer"]["guidanceId"]:
                        require_declared_choice_response(q_round, data.get("humanResponse"))
                        break
            config["_humanGuidanceAnswer"] = ag["answer"]
        from lib.acceptance.continuity import review_source
        from lib.conversation_sync.execution_identity import REVIEW_SOURCE_CONFIG_KEY
        from lib.identity import PrincipalContext
        if (source := review_source(get_turn(conversation_id, turn_id, user_id=user_id), principal or PrincipalContext.user(subject_id=f"user:{user_id}", owner_user_id=user_id))) is not None:
            config[REVIEW_SOURCE_CONFIG_KEY] = source
        result = create_attempt(
            conversation_id, turn_id, command_id=command_id, operation=operation, expected_projection_revision=int(expected),
            config=_durable_dispatch_config(config, request_started_at), resume_anchor=data.get("resumeAnchor"), input_update=input_update,
            expected_input_projection_revision=data.get("expectedInputProjectionRevision"), discard_later_turn_ids=req["discardLaterTurnIds"], user_id=user_id,
        )
        _bind_accepted_dispatch(result, user_id, trusted_dispatch=trusted_dispatch)
        try:
            self._start_accepted_attempt(result, user_id, config, data, abort_after_ts=request_started_at, execution_clock=execution_clock)
        except BaseException:
            if trusted_dispatch is not None:
                trusted_dispatch.checked()
            raise
        return self._finish_turn_ack(result, conversation_id, user_id, turn_id=turn_id)

    def execute_plan(self, conversation_id: str, turn_id: str, user_id: Any, body: Mapping[str, Any], *, request_started_at: float, execution_clock: ExecutionClock | None = None, principal=None) -> CommandOutcome:
        data = dict(body)
        req = _require_ok(_cmd("validate_execute_plan_request", data=_enc(data)))
        source = get_turn(conversation_id, turn_id, user_id=user_id)
        src_res = _cmd("validate_execute_plan_source", source=_enc(dict(source)), expected_revision=int(req["expectedProjectionRevision"]), expected_plan_id=req["planId"])
        if not src_res["ok"]:
            if src_res["kind"].startswith("conflict:"):
                raise LifecycleConflict(src_res["kind"].split(":", 1)[1], src_res["message"], source)
            raise BadRequest(src_res["message"])
        src = src_res["result"]
        handoff = plan_execution_document({"planText": src["planText"], "sourceTurnId": turn_id, "sourceProjectionRevision": int(src["sourceRevision"]), "contextMode": req["contextMode"]})
        if handoff is None or handoff.get("planId") != src["planId"]:
            raise ValueError("turn has an invalid proposed plan")
        config = _cmd("prepare_execute_plan_config", config=_enc(capture_execution_identity(dict(data.get("config") or {}), user_id, principal, issue_capabilities=True)))
        ep = _cmd("plan_execute_plan_turn_args", source=_enc(dict(source)), command_id=req["commandId"], turn_id=turn_id, handoff=handoff, request_started_at=float(request_started_at))
        result = create_turn_pair(conversation_id, config={**config, **ep["dispatchPatch"]}, user_id=user_id, **ep["kwargs"])
        self._start_accepted_attempt(result, user_id, config, data, abort_after_ts=request_started_at, execution_clock=execution_clock)
        return self._finish_turn_ack(result, conversation_id, user_id)

    def update_turn(self, conversation_id: str, turn_id: str, user_id: Any, body: Mapping[str, Any]) -> CommandOutcome:
        _require_ok(_cmd("validate_update_turn_request", body={"expectedProjectionRevision": _enc(body.get("expectedProjectionRevision")),
                                                               "projection": {} if isinstance(body.get("projection"), Mapping) else _enc(body.get("projection"))}, current_projection=None))
        current = get_turn(conversation_id, turn_id, user_id=user_id)
        authority = public_turn_with_stable_segments(current)
        safe = _without_client_plan_authority(projection_with_restored_browser_evidence(body["projection"], authority.get("projection") if isinstance(authority, Mapping) else None))
        cur_proj = current.get("projection") or {}
        safe.update(_cmd("extract_preserved_plan_fields", current_projection=_enc(dict(cur_proj)) if isinstance(cur_proj, Mapping) else None))
        return CommandOutcome(_public_result(update_turn_projection(
            conversation_id, turn_id, projection=projection_with_committed_steer_authors(safe, cur_proj),
            expected_projection_revision=int(body["expectedProjectionRevision"]), user_id=user_id,
        )))

    def mutate_turn_file_changes(self, conversation_id: str, turn_id: str, user_id: Any, body: Mapping[str, Any], *, operation: str) -> CommandOutcome:
        if operation not in ("undo", "redo"):
            raise ValueError("invalid file changes operation")
        if self._mutate_file_changes is None:
            raise RuntimeError("file changes command gateway is unavailable")
        if not str(body.get("commandId") or ""):
            raise BadRequest("commandId required", field="commandId")
        if body.get("expectedProjectionRevision") is None:
            raise BadRequest("expectedProjectionRevision required", field="expectedProjectionRevision")
        turn = get_turn(conversation_id, turn_id, user_id=user_id)
        res = _cmd("plan_file_changes_command", operation=operation, body=_pick(body, "commandId", "expectedProjectionRevision"), turn=_enc(dict(turn)))
        if not res["ok"]:
            raise ValueError(res["message"]) if res["kind"] == "value_error" else BadRequest(res["message"], field=res.get("field"))
        command_id, plan = res["commandId"], res["plan"]
        if plan["action"] == "idempotent_replay":
            return CommandOutcome({"turn": turn, "conversationRevision": get_conversation_revision(conversation_id, user_id=user_id),
                                   "idempotentReplay": True, **({"effect": plan["effect"]} if plan["effect"] else {})})
        if plan["needsPendingWrite"]:
            update_turn_projection(conversation_id, turn_id, projection=plan["pendingProjection"], expected_projection_revision=int(body["expectedProjectionRevision"]), user_id=user_id)
        task_id = plan["blockTaskId"] or (str(get_attempt(res["currentAttemptId"], user_id=user_id).get("taskId") or "") if res["currentAttemptId"] else "")
        if not task_id:
            self._settle_file_changes_projection(conversation_id, turn_id, user_id=user_id, command_id=command_id, state=plan["sourceState"], error="The turn has no executor task identity.")
            raise BadRequest("turn has no executor task identity")
        try:
            effect = dict(self._mutate_file_changes(operation, task_id, conversation_id, user_id))
            if effect.get("ok") is False:
                raise BadRequest(str(effect.get("error") or "file operation failed"))
        except Exception as exc:
            try:
                self._settle_file_changes_projection(conversation_id, turn_id, user_id=user_id, command_id=command_id, state=plan["sourceState"], error=str(exc))
            except Exception:
                logger.warning("Could not settle failed file command turn=%s command=%s", turn_id, command_id, exc_info=True)
            raise
        result = self._settle_file_changes_projection(conversation_id, turn_id, user_id=user_id, command_id=command_id, state=plan["targetState"], effect=effect)
        result["effect"] = effect
        return CommandOutcome(_public_result(result))

    @staticmethod
    def _settle_file_changes_projection(conversation_id: str, turn_id: str, *, user_id: Any, command_id: str, state: str, effect: Mapping[str, Any] | None = None, error: Any = None) -> dict[str, Any]:
        last_conflict: LifecycleConflict | None = None
        for _ in range(3):
            current = get_turn(conversation_id, turn_id, user_id=user_id)
            merged = _cmd("merge_file_changes_settlement", current=_enc(dict(current)), command_id=command_id, state=state,
                          effect=_enc(dict(effect)) if effect is not None else None, error=_enc(error))
            if not merged["ok"]:
                raise LifecycleConflict("stale_projection", merged["message"], current)
            try:
                return update_turn_projection(conversation_id, turn_id, projection=merged["projection"], expected_projection_revision=int(current.get("projectionRevision") or 0), user_id=user_id)
            except LifecycleConflict as exc:
                if exc.code != "stale_projection":
                    raise
                last_conflict = exc
        raise last_conflict or LifecycleConflict("stale_projection", "Could not settle file command")

    def create_lane(self, conversation_id: str, turn_id: str, user_id: Any, body: Mapping[str, Any]) -> CommandOutcome:
        return CommandOutcome(_public_result(create_branch_lane(conversation_id, turn_id, user_id=user_id, **_require_ok(_cmd("validate_create_lane_request", body=_enc(dict(body)))))))

    def delete_lane(self, conversation_id: str, turn_id: str, lane_id: str, user_id: Any) -> CommandOutcome:
        return CommandOutcome(_public_result(delete_branch_lane(conversation_id, turn_id, lane_id, user_id=user_id)))

    def delete_turns(self, conversation_id: str, user_id: Any, body: Mapping[str, Any]) -> CommandOutcome:
        return CommandOutcome(_public_result(delete_turns(conversation_id, list(body.get("turnIds") or []), user_id=user_id)))

    def abort_attempt(self, attempt_id: str, user_id: Any) -> CommandOutcome:
        return CommandOutcome(dict(abort_attempt(attempt_id, user_id=user_id) or {}), notify_legacy_clients=False)

    def abort_project_attempt(self, attempt_id: str, user_id: Any, *, provenance: str = "") -> CommandOutcome:
        from lib.turn_verdict import DISPATCH_GRANT_REVOKED
        return CommandOutcome(dict(abort_attempt(attempt_id, user_id=user_id, withdraw_dispatch=False, abort_reason=DISPATCH_GRANT_REVOKED, abort_detail=provenance) or {}), notify_legacy_clients=False)

    def hold_project_attempt(self, attempt_id: str, user_id: Any, *, provenance: str = "") -> CommandOutcome:
        from lib.turn_verdict import LEAD_HOLD
        return CommandOutcome(dict(abort_attempt(attempt_id, user_id=user_id, withdraw_dispatch=False, abort_reason=LEAD_HOLD, abort_detail=provenance) or {}), notify_legacy_clients=False)

    def record_perception(self, conversation_id: str, turn_id: str, user_id: Any, body: Mapping[str, Any]) -> CommandOutcome:
        return CommandOutcome(_public_result(record_turn_perception(conversation_id, turn_id, attempt_id=str(body.get("attemptId") or ""), observation=body, user_id=user_id) or {}), notify_legacy_clients=False)

    def _start_accepted_attempt(self, result: dict[str, Any], user_id: Any, request_config: Mapping[str, Any], request_data: Mapping[str, Any], *, abort_after_ts: float | None, execution_clock: ExecutionClock | None = None) -> None:
        try:
            plan = _cmd("plan_attempt_start",
                        result={"_needsStart": bool(result.get("_needsStart")), "attempt": {"attemptId": _enc((result.get("attempt") or {}).get("attemptId"))},
                                "turn": {"conversationId": _enc((result.get("turn") or {}).get("conversationId"))}},
                        request_config=_pick(request_config, "_goalRecoverySourceRunId", "_goalRecoveryAbortAfterTs"),
                        abort_after_ts=abort_after_ts, now_ts=time.time())
        except ValueError as err:
            raise RuntimeError(str(err)) from None
        if not plan["active"]:
            return
        attempt_id, abort_after_ts = plan["attemptId"], plan["abortAfterTs"]
        if self._start_task is None:
            if abort_after_ts is not None and self._was_aborted_after(plan["conversationId"], user_id, abort_after_ts):
                abort_attempt(attempt_id, user_id=user_id, withdraw_dispatch=False)
                return
            from lib.conversation_sync.worker_dispatch import dispatch_accepted_attempt
            dispatch_accepted_attempt(attempt_id, user_id=user_id)
            return
        with attempt_dispatch_lock(attempt_id):
            self._start_accepted_attempt_serialized(result, user_id, request_config, request_data, abort_after_ts=abort_after_ts, execution_clock=execution_clock)

    def _start_accepted_attempt_serialized(self, result: dict[str, Any], user_id: Any, request_config: Mapping[str, Any], request_data: Mapping[str, Any], *, abort_after_ts: float | None, execution_clock: ExecutionClock | None = None) -> None:
        from lib.conversation_sync.dispatch_contract import AttemptDispatchCancelled
        turn, attempt = result["turn"], result["attempt"]
        if not claim_attempt_start(attempt["attemptId"], user_id=user_id):
            return
        config, bound_task_id = dict(request_config), None

        def bind_registered_task(task_id: str) -> None:
            nonlocal bound_task_id
            if not (normalized := str(task_id or "")):
                raise RuntimeError("Executor registered an empty task id")
            if bound_task_id is not None:
                if bound_task_id != normalized:
                    raise RuntimeError("Executor registered two task identities")
                return
            if bind_task(attempt["attemptId"], normalized, user_id=user_id) is None:
                latest = get_attempt(attempt["attemptId"], user_id=user_id)
                if latest and latest.get("status") == "interrupted":
                    raise AttemptDispatchCancelled("Attempt cancelled before task binding")
                raise RuntimeError("Accepted attempt disappeared before task binding")
            bound_task_id = normalized

        def _fail(env=None, cause=None):
            fail_start(attempt["attemptId"], dict(env) if env is not None else attempt_start_error_envelope(), user_id=user_id)
            raise AttemptStartFailure(get_turn(turn["conversationId"], turn["turnId"], user_id=user_id), env) from cause

        try:
            config = restore_accepted_attempt_config(turn, attempt, user_id=user_id)
            task_id, error_response = self._start_task(
                turn["conversationId"], config, request_data, abort_after_ts, bind_registered_task,
                **({"execution_clock": execution_clock} if execution_clock is not None else {}),
            )
        except Exception as exc:
            if isinstance(exc, AttemptDispatchCancelled):
                return
            logger.exception("Attempt %s executor startup raised before task binding", str(attempt["attemptId"]))
            _fail(executor_start_error_envelope(exc, config), exc)
        if error_response is not None or bound_task_id != str(task_id or ""):
            _fail()

    def _deliver_while_running(
        self, conversation_id: str, user_id: Any, data: Mapping[str, Any], config: Mapping[str, Any],
        input_projection: Any, raw_message: Any, conflict: LifecycleConflict, *,
        output_actor: str, output_kind: str, conversation_defaults: Mapping[str, Any] | None,
        request_started_at: float, trusted_goal_objective: str | None = None,
    ) -> dict[str, Any] | None:
        from lib.turn_initiation import STEER_BLOCK_PREFIX, steer_author
        prep = _cmd("prepare_deliver_while_running", data=_pick(data, "injectMode", "commandId"), input_projection=_enc(input_projection),
                    raw_message=_enc(raw_message), conflict_turn=_enc(dict(conflict.turn)) if isinstance(conflict.turn, Mapping) else None, steer_block_prefix=STEER_BLOCK_PREFIX)
        if not prep["active"]:
            return None
        fallback = prep["preFallbackReason"]
        user_msg = dict(input_projection) if isinstance(input_projection, Mapping) else None
        if prep["injectMode"] == "steer":
            from lib.agent_inbox import enqueue_after_durable_commit
            from lib.agent_inbox._steer_preview import steer_preview_images
            from lib.storage.errors import StorageError
            from lib.tasks_pkg.committed_steers import executes_attempt_here
            steer_text, cmd_id, block_id, att_id = prep["steerText"], prep["commandId"], prep["blockId"], prep["attemptId"]
            author = steer_author(user_msg or {"content": steer_text}, actor=str(data.get("inputActor") or "human"))
            committed, already_committed, reused = None, bool(prep["alreadyCommitted"]), False
            if not fallback:
                _commit = lambda: commit_user_steer(conversation_id, att_id, command_id=cmd_id, text=steer_text, user_id=user_id,
                                                    images=steer_preview_images({"_user_msg": user_msg or {}}) or None, author=author)
                try:
                    if not executes_attempt_here(att_id, user_id=user_id):
                        if isinstance(receipt := _commit(), Mapping):
                            committed = dict(receipt)
                            logger.info("Conversation %s steer %s committed for remote attempt %s", conversation_id, cmd_id, att_id)
                        else:
                            fallback = "commit_not_persisted"
                    else:
                        enqueued, val = enqueue_after_durable_commit(
                            conversation_id, steer_text, _commit, priority="next", mode="user-steer",
                            extra={"injectionId": cmd_id, "blockId": block_id, "steerAuthor": author,
                                   "_user_msg": user_msg or {"role": "user", "content": steer_text}, "config": dict(config)},
                        )
                        committed = dict(val) if enqueued and isinstance(val, Mapping) else None
                        if committed is None:
                            fallback = "inbox_tombstoned" if not enqueued else "commit_not_persisted"
                except LifecycleConflict as exc:
                    if exc.code == "command_reused":
                        reused = True
                    else:
                        fallback = "steer_window_closed"
                except LifecycleNotFound:
                    fallback = "attempt_gone"
            if committed is not None:
                try:
                    committed = hydrate_user_steer(conversation_id, committed, user_id=user_id)
                except (StorageError, LifecycleNotFound):
                    logger.warning("Committed steer presentation unavailable conv=%s", conversation_id)
                return _cmd("build_steer_response", committed=_enc(dict(committed)), command_id=cmd_id, block_id=block_id,
                            conversation_id=conversation_id, already_committed=already_committed, fallback_revision=None)
            if reused and not already_committed:
                ordinal = conflict.turn.get("ordinal") if isinstance(conflict.turn, Mapping) else None
                try:
                    already_committed = any(
                        _cmd("turn_holds_steer", turn=_enc(dict(t)) if isinstance(t, Mapping) else None, block_id=block_id)
                        for t, _ in lane_turns_newest_first(conversation_id, str(data.get("laneId") or "main"), user_id=user_id, before_ordinal=ordinal if type(ordinal) is int else None)
                    )
                except StorageError:
                    logger.warning("Conversation %s lane %s unreadable while looking for steer %s", conversation_id, str(data.get("laneId") or "main"), block_id, exc_info=True)
                if not already_committed:
                    fallback = "steer_record_gone"
            if already_committed and fallback != "attempt_gone":
                return _cmd("build_steer_response", committed=None, command_id=cmd_id, block_id=block_id, conversation_id=conversation_id,
                            already_committed=True, fallback_revision=get_conversation_revision(conversation_id, user_id=user_id))
            logger.info("Conversation %s steer unavailable (%s); using durable queue", conversation_id, fallback or "unknown")
        from lib.message_queue import KIND_GOAL_CONTINUATION, KIND_REAL
        q_plan = _cmd(
            "plan_queued_delivery", data=_pick(data, "laneId", "parentTurnId", "runId", "inputActor", "inputKind"),
            raw_message=_enc(raw_message), input_projection=_enc(input_projection), steer_fallback_reason=fallback,
            trusted_goal_objective=bool(trusted_goal_objective), kind_goal=KIND_GOAL_CONTINUATION, kind_real=KIND_REAL,
            queue_id=str(uuid.uuid4()), now_ms=int(time.time() * 1000), command_id=str(data.get("commandId") or ""),
            output_actor=output_actor, output_kind=output_kind, request_started_at=float(request_started_at),
            conversation_defaults=dict(conversation_defaults) if conversation_defaults else None,
        )
        queued = create_turn_pair(conversation_id, input_projection=input_projection, config={**config, **q_plan["dispatchPatch"]}, user_id=user_id, **q_plan["kwargs"])
        queued.update(conversationId=conversation_id, latestTurn=conflict.turn, **({"steerFallback": True} if fallback else {}))
        return _public_result(queued)


def _answer_guidance_anchor(turn: Mapping[str, Any]) -> Mapping[str, Any] | None:
    return _cmd("answer_guidance_anchor", turn=_enc(dict(turn)))


def _answer_guidance_executor_config(projection: Mapping[str, Any], human_answer: Any) -> dict[str, Any]:
    rounds = list(projection.get("toolRounds") or []) if isinstance(projection.get("toolRounds"), list) else []
    prefix = scan_replayable_tool_round_prefix(rounds)
    gap = rounds[prefix.blocked_position] if prefix.blocked_position is not None and prefix.blocked_position < len(rounds) else None
    v = _cmd("validate_answer_guidance_gap_round", human_answer=_enc(human_answer), gap_round=_enc(dict(gap)) if isinstance(gap, Mapping) else None,
             blocked_position=prefix.blocked_position, blocked_reason=prefix.blocked_reason)
    from lib.human_gate_contract import require_declared_choice_response
    require_declared_choice_response(gap, v["response"])
    _, retained = checkpoint_retention_positions(rounds, prefix)
    completed = _cmd("build_answered_guidance_round", gap_round=_enc(dict(gap)), guidance_id=v["guidanceId"], response=v["response"])
    return {"checkpointImages": projection.get("images") or [], "checkpointToolRounds": pair_announced_tool_calls([rounds[p] for p in retained] + [completed])}


def _journal_resume_file_fields(turn: Mapping[str, Any], config: Mapping[str, Any]) -> dict[str, Any]:
    norm = _cmd("normalize_journal_resume_floor", turn=_pick(turn, "createdAt", "conversationId"), config=_pick(config, "projectPath", "projectPaths"))
    if not norm["active"]:
        return {}
    from lib.tasks_pkg.commit_round._derive import derive_round_modified_files
    files, _, _ = derive_round_modified_files({"id": "", "convId": norm["conversationId"], "created_at": norm["floor"]},
                                              norm["projectPath"], norm["projectPaths"], recover_conversation_journal=True)
    return {"checkpointModifiedFileList": files, "checkpointModifiedFiles": len(files)} if files else {}


def continue_retained_config(turn: Mapping[str, Any]) -> dict[str, Any]:
    return _resume_executor_config("continue", turn.get("projection") or {})


def _resume_executor_config(operation: str, projection: Mapping[str, Any], human_answer: Any = None) -> dict[str, Any]:
    if operation == "continue":
        config: dict[str, Any] = {"checkpointImages": projection.get("images") or []}
        if isinstance(rounds := projection.get("toolRounds"), list) and rounds:
            _, retained = checkpoint_retention_positions(rounds, scan_replayable_tool_round_prefix(rounds))
            if retained:
                config["checkpointToolRounds"] = pair_announced_tool_calls([rounds[p] for p in retained])
    elif operation == "checkpoint_resume":
        config = {"checkpointToolRounds": pair_announced_tool_calls(projection.get("toolRounds") or []), "checkpointImages": projection.get("images") or []}
    elif operation == "answer_guidance":
        config = _answer_guidance_executor_config(projection, human_answer)
    else:
        return {}
    config.update(_cmd("resume_checkpoint_carry_fields",
                       projection=_pick(projection, "modifiedFileList", "modifiedFiles", "modifiedFilesTruncated", "todoState", "usage", "usageComplete", "apiRounds", "segments"),
                       rounds=[{"attemptId": r.get("attemptId")} if isinstance(r, Mapping) else {} for r in (config.get("checkpointToolRounds") or [])]))
    return config


__all__ = ["AttemptStartFailure", "CommandOutcome", "ConversationTurnCommandService", "attempt_start_error_envelope", "continue_retained_config"]
