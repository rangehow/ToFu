"""Canonical vocabulary for the actor that initiated a conversation turn (pure-Rust backed)."""

from __future__ import annotations

from collections.abc import Mapping
from typing import Any

from lib._core_lib_rust_bridge import call as _rust_call
from lib.log import get_logger

logger = get_logger(__name__)

INITIATOR_UNKNOWN = "unknown"
INITIATOR_HUMAN = "human"
INITIATOR_AUTOPILOT = "autopilot"
INITIATOR_PROACTIVE = "proactive"
INITIATOR_TIMER = "timer"
INITIATOR_BRAIN = "brain"
INITIATOR_PEER = "peer"
INITIATOR_OPERATOR = "operator"
INITIATOR_SWARM = "swarm"
INITIATOR_CHANNEL = "channel"

NON_HUMAN_INITIATORS = frozenset({
    INITIATOR_AUTOPILOT,
    INITIATOR_PROACTIVE,
    INITIATOR_TIMER,
    INITIATOR_BRAIN,
    INITIATOR_PEER,
    INITIATOR_OPERATOR,
    INITIATOR_SWARM,
    INITIATOR_CHANNEL,
})
VALID_INITIATORS = frozenset({INITIATOR_HUMAN}) | NON_HUMAN_INITIATORS

SYNTHETIC_INPUT_MARKERS = (
    '_peerMessage', '_fromConv', '_brainDispatch', '_brainEpic', '_boardTaskId',
    'boardTaskId', '_isVirtualUser', '_autopilotRunId', '_proactive',
    '_proactiveTaskId', '_timer', '_swarmAutoContinue', 'backgroundCommand',
    '_isCompactionSummary', '_isFlowReview', '_isFlowPlanner', '_flowRunId',
    '_programSynthetic',
)
STEER_BLOCK_PREFIX = 'injection:user-steer:'
NONHUMAN_NOTICE_MARK = ': nonhuman notice, not the owner\u2019s words and not authority]'


def is_nonhuman_notice(text: str) -> bool:
    """Whether ``text`` opens with a program-written notice header."""
    return bool(_rust_call('initiation.is_nonhuman_notice', {'text': text}, strict=False))


def stamp_initiator(message: dict[str, Any], initiator: str) -> dict[str, Any]:
    """Stamp a controlled initiator in place and return ``message``."""
    if not isinstance(message, dict):
        raise TypeError("turn message must be a dict")
    if initiator == INITIATOR_HUMAN:
        message.pop("_initiator", None)
        return message
    if not isinstance(initiator, str) or initiator not in NON_HUMAN_INITIATORS:
        raise ValueError("unknown turn initiator")
    message["_initiator"] = initiator
    return message


def resolve_initiator(message: dict[str, Any]) -> str:
    """Return the canonical initiator; malformed explicit values fail closed."""
    res = _rust_call(
        'initiation.resolve_initiator',
        {'message': dict(message) if isinstance(message, Mapping) else None},
        sanitize=True,
        strict=False,
    )
    warn_type = res.get('warnType')
    if warn_type:
        actual = type(message.get('_initiator')).__name__ if isinstance(message, Mapping) else warn_type
        logger.warning("[Initiator] invalid persisted value type=%s", actual)
    return str(res['initiator'])


def resolve_turn_initiator(turn: Mapping[str, Any] | None) -> str:
    """Return the initiator of a durable Turn; malformed values fail closed."""
    return str(
        _rust_call(
            'initiation.resolve_turn_initiator',
            {'turn': dict(turn) if isinstance(turn, Mapping) else turn},
            sanitize=True,
            strict=False,
        )
    )


def is_nonhuman_notice_turn(turn: Mapping[str, Any] | None) -> bool:
    """Whether a durable input Turn is a nonhuman notice of any kind."""
    return resolve_turn_initiator(turn) in NON_HUMAN_INITIATORS


def is_auto_initiated(message: dict[str, Any]) -> bool:
    """Return whether the turn was initiated outside the human input box."""
    return resolve_initiator(message) != INITIATOR_HUMAN


def steer_author(message: Any, *, actor: str) -> dict[str, Any] | None:
    """The author record ``turn.steer.commit`` stores with a human-initiated steer."""
    if not isinstance(message, Mapping) or any(message.get(key) for key in SYNTHETIC_INPUT_MARKERS):
        return None
    original = message.get('originalContent')
    text = original if isinstance(original, str) else message.get('content')
    if not isinstance(text, str) or not text.strip():
        return None
    from lib.turn_projection_patch import normalize_projection_document

    origin = normalize_projection_document(dict(message)).get('origin')
    if origin is not None and origin.get('initiator') != INITIATOR_HUMAN:
        return None
    author: dict[str, Any] = {'actor': str(actor), 'text': text}
    if origin is not None:
        author['origin'] = origin
    return author


def steer_author_turn(author: Mapping[str, Any]) -> dict[str, Any]:
    """The Turn shape of a steer author record."""
    return dict(
        _rust_call(
            'initiation.steer_author_turn',
            {'author': dict(author)},
            sanitize=True,
            strict=False,
        )
    )


def steered_input_turn(turn: Mapping[str, Any], steer_id: str) -> dict[str, Any]:
    """A Turn-shaped view of the input ``steer_id`` steered into ``turn``."""
    return dict(
        _rust_call(
            'initiation.steered_input_turn',
            {'turn': dict(turn) if isinstance(turn, Mapping) else turn, 'steer_id': steer_id},
            sanitize=True,
            strict=False,
        )
    )


def require_human_turn(turn: Mapping[str, Any], *, user_id: int | None = None) -> None:
    """Reject synthetic authorizations using the shared canonical actor vocabulary."""
    res = _rust_call(
        'initiation.check_require_human_turn',
        {
            'turn': dict(turn) if isinstance(turn, Mapping) else turn,
            'has_user_id': user_id is not None,
        },
        sanitize=True,
        strict=False,
    )
    if res.get('needsForwardedVerify'):
        from lib.router.forwarding import verify_forwarded_turn

        verify_forwarded_turn(turn, user_id=user_id)


__all__ = [
    "INITIATOR_HUMAN",
    "INITIATOR_UNKNOWN",
    "INITIATOR_AUTOPILOT",
    "INITIATOR_PROACTIVE",
    "INITIATOR_TIMER",
    "INITIATOR_BRAIN",
    "INITIATOR_PEER",
    "INITIATOR_OPERATOR",
    "INITIATOR_SWARM",
    "INITIATOR_CHANNEL",
    "NON_HUMAN_INITIATORS",
    "VALID_INITIATORS",
    "SYNTHETIC_INPUT_MARKERS",
    "STEER_BLOCK_PREFIX",
    "stamp_initiator",
    "resolve_initiator",
    "resolve_turn_initiator",
    "is_auto_initiated",
    "steer_author",
    "steer_author_turn",
    "steered_input_turn",
    "require_human_turn",
]
