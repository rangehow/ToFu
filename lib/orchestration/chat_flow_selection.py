"""Policy and definition resolution for Flow-backed chat selection (Rust-backed)."""

from __future__ import annotations

from typing import Final

from lib.log import get_logger
from lib.orchestration._rust_bridge import call as _rust_call
from lib.orchestration.errors import DefinitionServiceError

logger = get_logger(__name__)

CHAT_FLOW_ENTRY_SELECTED: Final = 'selected'
CHAT_FLOW_ENTRY_AUTOPILOT: Final = 'autopilot'
CHAT_FLOW_ENTRY_NONE: Final = ''
CHAT_FLOW_BUILTINS: Final = frozenset({'autopilot'})


def select_chat_flow_entry(config: dict | None) -> str:
    slim = {
        k: config[k] for k in ('flowDefinition', 'flowBuiltin', 'flowId', 'autopilot')
        if isinstance(config, dict) and k in config
    }
    return _rust_call('chat.select_entry', {'config': slim})


def resolve_chat_flow_definition(config: dict, *, definition_service) -> tuple[dict | None, str]:
    name = config.get('flowBuiltin') if isinstance(config.get('flowBuiltin'), str) else ''
    stored_id = config.get('flowId') if isinstance(config.get('flowId'), str) else ''
    try:
        resolved = definition_service.resolve(
            inline=config.get('flowDefinition'), builtin=name,
            stored_id=stored_id, require_inline_nodes=True,
        )
    except DefinitionServiceError as error:
        logger.warning('[FlowChat] failed to resolve stored flow %r: %s', stored_id, error)
        return None, ''
    if resolved.definition is not None:
        return resolved.definition, resolved.source
    if name:
        logger.warning('[FlowChat] unknown flowBuiltin %r — ignoring', name)
    if stored_id:
        logger.warning('[FlowChat] flowId %r not found in store — ignoring', stored_id)
    return None, ''


__all__ = [
    'CHAT_FLOW_BUILTINS', 'CHAT_FLOW_ENTRY_AUTOPILOT', 'CHAT_FLOW_ENTRY_NONE',
    'CHAT_FLOW_ENTRY_SELECTED', 'resolve_chat_flow_definition', 'select_chat_flow_entry',
]
