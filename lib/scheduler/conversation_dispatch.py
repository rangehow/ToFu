"""Dispatch scheduler-owned conversation work through turn-native commands.

Input validation, tools_config parsing, projection kind selection, and outcome
classification execute in Rust (`tofu-scheduler-cli`).
"""

from __future__ import annotations

import time
from dataclasses import dataclass
from typing import Any, Literal

from lib.conversation_sync.command_service import AttemptStartFailure
from lib.conversation_sync.runtime import conversation_turn_commands
from lib.log import get_logger, task_log_tag
from lib.scheduler._shared import build_task_config, build_turn_ctx_snapshot
from lib.storage import get_storage_client
from lib.turn_initiation import INITIATOR_PROACTIVE, INITIATOR_TIMER, stamp_initiator
from lib.turn_lifecycle import LifecycleConflict, LifecycleNotFound

from ._rust_bridge import call as _rust_call

logger = get_logger(__name__)


@dataclass(frozen=True, slots=True)
class ScheduledTurnDispatch:
    """Typed scheduler outcome."""

    disposition: Literal[
        'started', 'steered', 'queued', 'busy', 'target_missing', 'start_failed',
    ]
    task_id: str = ''
    queue_id: str = ''
    input_turn_id: str = ''
    replayed: bool = False

    @property
    def accepted(self) -> bool:
        """The input is durable and will reach the model without a retry."""
        return self.disposition in ('started', 'steered', 'queued')


def _build_swarm_continuation_config(
    settings: dict[str, Any],
    tools_config: dict[str, Any],
    overrides: dict[str, Any],
) -> dict[str, Any] | None:
    """Share chat defaults, not attended authority or scheduler overrides."""
    from lib.conv_config import resolve_conv_config

    _rust_call('config.validate_swarm_overrides', {
        'tools_config': tools_config,
        'overrides': overrides,
    })
    controls = {'_swarmAutoContinue': True, 'schedulerEnabled': False}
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
        return None
    _drop_expanding_chat_mode(config)
    config['convDesktopEnabled'] = conversation_desktop_enabled
    config.update(controls)
    return config


def _drop_expanding_chat_mode(config: dict[str, Any]) -> None:
    """Keep chat mode only when its flag expansion would grant no tool."""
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
    """The model ``dispatch_scheduled_turn`` would run for this conversation now."""
    settings: dict[str, Any] = {}
    if conversation_id:
        snapshot = get_storage_client().query(
            'conversation.get',
            {'conv_id': conversation_id, 'user_id': int(user_id), 'derive_messages': False},
        )
        settings = dict(((snapshot or {}).get('metadata') or {}).get('settings') or {})
    return build_task_config({}, settings, owner=int(user_id))['model']


def dispatch_scheduled_turn(
    conversation_id: str,
    user_message: dict[str, Any],
    tools_config: str | dict,
    *,
    user_id: int,
    command_id: str,
    log_prefix: str = '',
    input_actor: str = 'human',
    input_kind: str = 'input',
    turn_kind: str = '',
    parent_turn_id: str | None = None,
    require_parent_is_lane_tail: bool = False,
    require_parent_not_stopped: bool = False,
    config_overrides: dict[str, Any] | None = None,
    inject_mode: str = '',
) -> ScheduledTurnDispatch:
    """Create one input/output pair and start its bound executor atomically."""
    owner_id = int(user_id)
    prepared = _rust_call('dispatch.prepare_turn', {
        'user_id': owner_id,
        'command_id': command_id or '',
        'user_message': user_message,
        'tools_config': tools_config if isinstance(tools_config, (str, dict)) else dict(tools_config or {}),
        'turn_kind': turn_kind or '',
    })

    settings = _owned_conversation_settings(conversation_id, owner_id)
    if settings is None:
        logger.error('%s Conversation %s not found', log_prefix, conversation_id)
        return ScheduledTurnDispatch('target_missing')
    if prepared['invalid_tools_config']:
        logger.warning('%s Invalid scheduler tools_config', log_prefix)

    parsed_tools = prepared['parsed_tools']
    projection = prepared['projection']
    if '_ctx' in user_message:
        projection['_ctx'] = user_message['_ctx']
    if prepared['initiator'] == 'timer':
        stamp_initiator(projection, INITIATOR_TIMER)
    elif prepared['initiator'] == 'proactive':
        stamp_initiator(projection, INITIATOR_PROACTIVE)
    kind = prepared['kind']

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
                'commandId': command_id,
                'inputTurn': projection,
                'config': task_config,
                'kind': kind,
                'actor': 'assistant',
                'inputActor': input_actor,
                'inputKind': input_kind,
                'parentTurnId': parent_turn_id,
                'requireParentIsLaneTail': require_parent_is_lane_tail,
                'requireParentNotStopped': require_parent_not_stopped,
                **({'injectMode': inject_mode} if inject_mode else {}),
            },
            request_started_at=time.time(),
        ).value
    except LifecycleConflict as exc:
        if exc.code != 'lane_busy':
            raise
        logger.info('%s Conversation lane busy; dispatch deferred', log_prefix)
        return ScheduledTurnDispatch('busy')
    except LifecycleNotFound:
        return ScheduledTurnDispatch('target_missing')
    except AttemptStartFailure:
        logger.error('%s Durable turn exists but executor start failed', log_prefix)
        return ScheduledTurnDispatch('start_failed')

    classified = _rust_call('dispatch.classify_outcome', {'outcome': outcome or {}})
    replayed = bool(classified['replayed'])
    replay_note = ' (replay: nothing new delivered)' if replayed else ''
    disp = classified['disposition']
    if disp == 'steered':
        logger.info('%s Delivered into the live turn (steer) conv=%s block=%s%s',
                    log_prefix, conversation_id, classified['block_id'], replay_note)
        return ScheduledTurnDispatch('steered', replayed=replayed)
    if disp == 'queued':
        logger.info('%s Queued behind the live turn conv=%s queue=%s position=%s%s',
                    log_prefix, conversation_id, classified['queue_id'][:8],
                    classified['position'], replay_note)
        return ScheduledTurnDispatch(
            'queued', queue_id=classified['queue_id'],
            input_turn_id=classified['input_turn_id'], replayed=replayed)
    if disp == 'start_failed':
        logger.warning('%s Turn command returned no executor task', log_prefix)
        return ScheduledTurnDispatch('start_failed')
    logger.info('%s Started turn-native task %s in conv=%s%s',
                log_prefix, task_log_tag(classified['task_id']),
                conversation_id, replay_note)
    return ScheduledTurnDispatch(
        'started', classified['task_id'],
        input_turn_id=classified['input_turn_id'], replayed=replayed)


__all__ = ['ScheduledTurnDispatch', 'dispatch_scheduled_turn', 'scheduled_turn_model']
