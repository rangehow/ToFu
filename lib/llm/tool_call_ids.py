# HOT_PATH
"""Provider wire contracts for tool-call correlation IDs (Rust-backed)."""

from __future__ import annotations

import re
from collections.abc import Iterable, Iterator, Mapping
from dataclasses import dataclass, replace
from itertools import islice, repeat
from typing import Any

from lib.conversation_sync.settled_rows import is_settled, memo_get, memo_put
from lib.llm._rust_bridge import call as _rust_call

MISTRAL_TOOL_CALL_ID_CHARS = 9


@dataclass(frozen=True)
class ToolCallIdContract:
    """Validation one provider applies to each tool-call ID it receives."""

    name: str
    invalid_char: re.Pattern[str] | None = None
    max_length: int | None = None
    fixed_length: bool = False

    def _spec(self) -> dict[str, Any]:
        return {
            "name": self.name,
            "invalid_char_pattern": self.invalid_char.pattern if self.invalid_char is not None else None,
            "max_length": self.max_length,
            "fixed_length": self.fixed_length,
        }

    def accepts(self, value: str) -> bool:
        return bool(_rust_call("tool_call_ids_accepts", {"spec": self._spec(), "value": value}))

    def narrowed(self, other: 'ToolCallIdContract') -> 'ToolCallIdContract':
        """Return the contract satisfied only by IDs both contracts accept."""
        patterns = {pattern.pattern: pattern for pattern
                    in (self.invalid_char, other.invalid_char) if pattern}
        invalid_char = (next(iter(patterns.values())) if len(patterns) == 1
                        else re.compile('|'.join(f'(?:{key})' for key in patterns))
                        if patterns else None)
        lengths = [length for length in (self.max_length, other.max_length)
                   if length is not None]
        return replace(self, name=f'{self.name}+{other.name}',
                       invalid_char=invalid_char,
                       max_length=min(lengths) if lengths else None,
                       fixed_length=self.fixed_length or other.fixed_length)


ANTHROPIC_MESSAGES = ToolCallIdContract(
    'anthropic_messages', invalid_char=re.compile(r'[^a-zA-Z0-9_-]'))
OPENAI_CHAT_COMPLETIONS = ToolCallIdContract(
    'openai_chat_completions', max_length=40)
OPENAI_RESPONSES = ToolCallIdContract('openai_responses', max_length=64)
MISTRAL = ToolCallIdContract(
    'mistral', invalid_char=re.compile(r'[^a-zA-Z0-9]'),
    max_length=MISTRAL_TOOL_CALL_ID_CHARS, fixed_length=True)
PORTABLE = ANTHROPIC_MESSAGES.narrowed(OPENAI_CHAT_COMPLETIONS).narrowed(
    OPENAI_RESPONSES)

_PROTOCOL_CONTRACTS = {
    'anthropic': ANTHROPIC_MESSAGES,
    'responses': OPENAI_RESPONSES,
}


def tool_call_id_contract(protocol: str, logical_model: str) -> ToolCallIdContract:
    """Return the contract for one request on ``protocol`` to ``logical_model``."""
    from lib.model_catalog._creator_identity import creator_family

    family = creator_family(logical_model)
    if family == 'mistral':
        return MISTRAL
    contract = _PROTOCOL_CONTRACTS.get(protocol, OPENAI_CHAT_COMPLETIONS)
    if family == 'anthropic' and contract is not ANTHROPIC_MESSAGES:
        contract = contract.narrowed(ANTHROPIC_MESSAGES)
    return contract


def portable_tool_call_id(stem: str, suffix: str) -> str:
    """Spell ``{stem}_{suffix}`` within ``PORTABLE``; ``suffix`` is kept whole."""
    return _rust_call("tool_call_ids_portable", {"stem": stem or "", "suffix": suffix})


def _digest(text: str) -> str:
    return _rust_call("tool_call_ids_digest", {"text": text})


def correlation_ids(message: Mapping[str, Any]) -> Iterator[str]:
    """Correlation IDs an adapter emits for one canonical message."""
    return iter(_rust_call("tool_call_ids_correlation_ids", {"message": message}))


def wire_tool_call_ids(messages: Iterable[Any],
                       contract: ToolCallIdContract, *,
                       accepted_prefix: int = 0) -> dict[str, str]:
    """Map every ID the contract rejects to its wire spelling."""
    messages = list(messages)
    if not any(map(rejects_an_id, (
            message for message in islice(messages, accepted_prefix, None)
            if isinstance(message, Mapping)), repeat(contract))):
        return {}
    mapping_msgs = [message for message in messages if isinstance(message, Mapping)]
    return _rust_call("tool_call_ids_wire_map", {
        "messages": mapping_msgs,
        "spec": contract._spec(),
    })


def rejects_an_id(message: Mapping[str, Any], contract: ToolCallIdContract) -> bool:
    """Whether ``message`` holds a correlation ID ``contract`` rejects."""
    if not is_settled(message):
        return bool(_rust_call("tool_call_ids_rejects", {
            "message": message,
            "spec": contract._spec(),
        }))
    key = (_REJECTS_KEY, contract)
    held = memo_get(message, key)
    if held is None:
        held = memo_put(message, key, bool(_rust_call("tool_call_ids_rejects", {
            "message": message,
            "spec": contract._spec(),
        })))
    return held


_REJECTS_KEY = ('tool-call-ids', 'rejects')


def respell_chat_message(message: dict, wire_ids: Mapping[str, str]) -> dict:
    """Return ``message`` with Chat Completions correlation IDs respelled."""
    if not wire_ids:
        return message
    res = _rust_call("tool_call_ids_respell_message", {
        "message": message,
        "wire_ids": dict(wire_ids),
    })
    return res["message"] if res.get("changed") else message


__all__ = [
    'ANTHROPIC_MESSAGES',
    'MISTRAL',
    'MISTRAL_TOOL_CALL_ID_CHARS',
    'OPENAI_CHAT_COMPLETIONS',
    'OPENAI_RESPONSES',
    'PORTABLE',
    'ToolCallIdContract',
    'portable_tool_call_id',
    'rejects_an_id',
    'respell_chat_message',
    'tool_call_id_contract',
    'wire_tool_call_ids',
]
