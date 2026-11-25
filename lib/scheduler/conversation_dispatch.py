"""Dispatch scheduler-owned conversation work through turn-native commands."""

from __future__ import annotations

import json
import time
from dataclasses import dataclass
from typing import Any, Literal

from lib.conversation_sync.command_service import AttemptStartFailure
from lib.conversation_sync.runtime import conversation_turn_commands
from lib.turn_initiation import (
    INITIATOR_PROACTIVE,
    INITIATOR_TIMER,
    stamp_initiator,
)
from lib.log import get_logger, task_log_tag
from lib.scheduler._shared import build_task_config, build_turn_ctx_snapshot
from lib.storage import get_storage_client
from lib.turn_lifecycle import LifecycleConflict, LifecycleNotFound


logger = get_logger(__name__)


@dataclass(frozen=True, slots=True)
class ScheduledTurnDispatch:
    """Typed scheduler outcome.

    ``task_id`` exists only for ``started``. ``steered`` and ``queued`` are
    ACCEPTED deliveries into a lane that was busy at dispatch time: the message
    is already durable inside the live turn's inbox or the conversation queue,
    so the caller's obligation is settled even though no executor task of its
    own exists yet. ``busy`` means nothing was accepted and the caller owns a
    retry. ``replayed``: the conversation had already accepted this command id,
    so this dispatch delivered nothing and reports that earlier acceptance,
    whatever this message carried.
    """

    disposition: Literal[
        "started", "steered", "queued", "busy", "target_missing",
        "start_failed",
    ]
    task_id: str = ""
    queue_id: str = ""
    # The submitted input Turn of a ``started`` or ``queued`` pair: the request
    # this input opens (a steer joins another request and has none).
    input_turn_id: str = ""
    replayed: bool = False

    @property
    def accepted(self) -> bool:
        """The input is durable and will reach the model without a retry."""
        return self.disposition in ("started", "steered", "queued")


def _build_swarm_continuation_config(
    settings: dict[str, Any],
    tools_config: dict[str, Any],
    overrides: dict[str, Any],
) -> dict[str, Any] | None:
    """Share chat defaults, not attended authority or scheduler overrides.

    The swarm caller carries no accepted parent attempt/config. Conversation
    settings cannot reconstruct global prompt/tool policy, so nondefault parent
    policy must still fail replay validation rather than be guessed here.
    """
    from lib.conv_config import resolve_conv_config

    controls = {'_swarmAutoContinue': True, 'schedulerEnabled': False}
    if tools_config or any(
        key not in controls or value is not controls[key]
        for key, value in overrides.items()
    ):
        raise ValueError('Swarm continuation accepts only its fixed control overrides')

    # The old scheduler builder never inherited these attended capabilities or
    # selected a Flow. Canonical defaults must not silently grant them now.
    # The conversation's PERSISTED device selection is read before the clamp:
    # ``desktopEnabled`` below drives this continuation's desktop tools, but a
    # conversation-capability tool such as ``await_device`` must see the same
    # value its attended Turn saw (lib/tools/registry/_build.py).
    conversation_desktop_enabled = bool(settings.get('desktopEnabled'))
    config = resolve_conv_config(conv_settings={
        **settings,
        'activeFlow': '',
        'autopilotEnabled': False,
        'desktopEnabled': False,
        'humanGuidanceEnabled': False,
        'schedulerEnabled': False,
    }, is_active=False)
    if config['planMode']:
        # Plan normalization at task start enables human guidance again. Keep
        # its read-only restriction by deferring, not by dropping Plan or
        # pretending a guidance=False clamp would survive that boundary.
        return None

    _drop_expanding_chat_mode(config)
    config['convDesktopEnabled'] = conversation_desktop_enabled
    config.update(controls)
    return config


def _drop_expanding_chat_mode(config: dict[str, Any]) -> None:
    """Keep chat mode only when its flag expansion would grant no tool.

    Chat mode can expand atomic flags later in model_config. A scheduled turn
    keeps its narrower tool choices instead of gaining tools for parity.
    """
    from lib.tasks_pkg.chat_mode import apply_chat_mode

    if any(config.get(key) != value
           for key, value in apply_chat_mode(config).items() if key != 'chatMode'):
        config.pop('chatMode', None)


def _owned_conversation_settings(conversation_id: str, user_id: int) -> dict[str, Any] | None:
    snapshot = get_storage_client().query('conversation.get', {
        'conv_id': conversation_id, 'user_id': user_id, 'derive_messages': False,
    })
    return None if snapshot is None else dict((snapshot.get('metadata') or {}).get('settings') or {})


def swarm_continuation_available(conversation_id: str, *, user_id: int) -> bool:
    """Read-only admission preflight; dispatch rechecks after the parent settles."""
    settings = _owned_conversation_settings(conversation_id, user_id)
    return settings is not None and _build_swarm_continuation_config(settings, {}, {}) is not None


def scheduled_turn_model(conversation_id: str | None, *, user_id: int) -> str:
    """The model ``dispatch_scheduled_turn`` would run for this conversation now.

    ``None`` (a Project Router not provisioned yet) resolves the owner's default
    model, exactly as that conversation's first scheduled turn would.
    """
    settings: dict[str, Any] = {}
    if conversation_id:
        snapshot = get_storage_client().query(
            "conversation.get",
            {"conv_id": conversation_id, "user_id": int(user_id), "derive_messages": False},
        )
        settings = dict(((snapshot or {}).get("metadata") or {}).get("settings") or {})
    return build_task_config({}, settings, owner=int(user_id))["model"]


def dispatch_scheduled_turn(
    conversation_id: str,
    user_message: dict[str, Any],
    tools_config: str | dict,
    *,
    user_id: int,
    command_id: str,
    log_prefix: str = "",
    input_actor: str = "human",
    input_kind: str = "input",
    turn_kind: str = "",
    parent_turn_id: str | None = None,
    require_parent_is_lane_tail: bool = False,

    require_parent_not_stopped: bool = False,
    config_overrides: dict[str, Any] | None = None,
    inject_mode: str = "",
) -> ScheduledTurnDispatch:
    """Create one input/output pair and start its bound executor atomically.

    ``inject_mode`` selects the conversation-command delivery lane for a busy
    target: ``steer`` commits the message into the live attempt (falling back
    to ``queue`` when the steer window has closed), ``queue`` always waits for
    the next turn, and the empty default preserves the historical bare
    ``lane_busy`` outcome. A caller that treats any non-``started`` outcome as
    a failure must keep the default; a readiness watcher opts in because its
    due obligation has no other owner.
    """
    owner_id = int(user_id)
    if owner_id < 1:
        raise ValueError("A positive scheduler owner is required")
    if not command_id:
        raise ValueError("A stable scheduler command id is required")

    settings = _owned_conversation_settings(conversation_id, owner_id)
    if settings is None:
        logger.error("%s Conversation %s not found", log_prefix, conversation_id)
        return ScheduledTurnDispatch("target_missing")
    if isinstance(tools_config, str):
        try:
            parsed_tools = json.loads(tools_config or "{}")
        except (json.JSONDecodeError, TypeError):
            logger.warning("%s Invalid scheduler tools_config", log_prefix)
            parsed_tools = {}
    else:
        parsed_tools = dict(tools_config or {})

    projection = dict(user_message)
    projection.pop("role", None)
    if projection.get("_timer"):
        stamp_initiator(projection, INITIATOR_TIMER)
        kind = "timer_reply"
    elif projection.get("_proactive"):
        stamp_initiator(projection, INITIATOR_PROACTIVE)
        kind = "proactive_reply"
    else:
        kind = "scheduled_reply"
    if turn_kind:
        kind = turn_kind
    if kind == 'swarm_autocontinue_reply':
        task_config = _build_swarm_continuation_config(
            settings, parsed_tools, dict(config_overrides or {}))
        if task_config is None:
            logger.info('%s Swarm continuation deferred: Plan requires human guidance',
                        log_prefix)
            return ScheduledTurnDispatch('start_failed')
    else:
        from lib.tasks_pkg.plan_mode import plan_mode_enabled

        if plan_mode_enabled(settings):
            # Plan mode is read-only and runs with human guidance, which a
            # scheduled turn never gains; delivering now would escape the
            # plan. Nothing is accepted: a timer keeps its ready verdict and
            # retries without a new check.
            logger.info('%s Conversation is in Plan mode; scheduled turn deferred',
                        log_prefix)
            return ScheduledTurnDispatch('busy')
        task_config = build_task_config(parsed_tools, settings, owner=owner_id)
        task_config.update(dict(config_overrides or {}))
        _drop_expanding_chat_mode(task_config)
    if '_ctx' not in projection and 'contextSnapshot' not in projection:
        ctx_snapshot = build_turn_ctx_snapshot(task_config)
        if ctx_snapshot is not None:
            projection['_ctx'] = ctx_snapshot

    try:
        outcome = conversation_turn_commands.create_turn(
            conversation_id,
            owner_id,
            {
                "commandId": command_id,
                "inputTurn": projection,
                "config": task_config,
                "kind": kind,
                "actor": "assistant",
                "inputActor": input_actor,
                "inputKind": input_kind,
                "parentTurnId": parent_turn_id,
                "requireParentIsLaneTail": require_parent_is_lane_tail,

                "requireParentNotStopped": require_parent_not_stopped,
                **({"injectMode": inject_mode} if inject_mode else {}),
            },
            request_started_at=time.time(),
        ).value
    except LifecycleConflict as exc:
        if exc.code != "lane_busy":
            raise
        logger.info("%s Conversation lane busy; dispatch deferred", log_prefix)
        return ScheduledTurnDispatch("busy")
    except LifecycleNotFound:
        return ScheduledTurnDispatch("target_missing")
    except AttemptStartFailure:
        logger.error("%s Durable turn exists but executor start failed", log_prefix)
        return ScheduledTurnDispatch("start_failed")
    replayed = bool(outcome.get("idempotentReplay"))
    replay_note = " (replay: nothing new delivered)" if replayed else ""
    if outcome.get("steered"):
        logger.info(
            "%s Delivered into the live turn (steer) conv=%s block=%s%s",
            log_prefix,
            conversation_id,
            str(outcome.get("blockId") or ""),
            replay_note,
        )
        return ScheduledTurnDispatch("steered", replayed=replayed)
    queue_id = str(outcome.get("queueId") or "")
    input_turn_id = str((outcome.get("submittedTurn") or {}).get("turnId") or "")
    if outcome.get("queued") and queue_id:
        logger.info(
            "%s Queued behind the live turn conv=%s queue=%s position=%s%s",
            log_prefix,
            conversation_id,
            queue_id[:8],
            outcome.get("position"),
            replay_note,
        )
        return ScheduledTurnDispatch("queued", queue_id=queue_id, input_turn_id=input_turn_id,
                                     replayed=replayed)
    task_id = str((outcome.get("attempt") or {}).get("taskId") or "")
    if not task_id:
        logger.warning("%s Turn command returned no executor task", log_prefix)
        return ScheduledTurnDispatch("start_failed")
    logger.info(
        "%s Started turn-native task %s in conv=%s%s",
        log_prefix,
        task_log_tag(task_id),
        conversation_id,
        replay_note,
    )
    return ScheduledTurnDispatch("started", task_id, input_turn_id=input_turn_id, replayed=replayed)


__all__ = ["ScheduledTurnDispatch", "dispatch_scheduled_turn", "scheduled_turn_model"]
