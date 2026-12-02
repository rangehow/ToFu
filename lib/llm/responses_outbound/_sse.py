"""lib/llm/responses_outbound/_sse.py — Responses API SSE → OpenAI chunks (Rust-backed)."""

from __future__ import annotations

from lib.llm._rust_bridge import (
    call as _rust_call,
    daemon_generation as _daemon_generation,
    queue_drop as _queue_drop,
)
from lib.llm.responses_outbound._to_responses import (
    _REPLAY_RESPONSE_ITEM_TYPES,
)
from lib.log import get_logger

logger = get_logger(__name__)

__all__ = ['ResponsesSSETranslator']

_CAPTURE_ITEM_TYPES = _REPLAY_RESPONSE_ITEM_TYPES | frozenset({'compaction'})
_KNOWN_IGNORED_EVENTS = frozenset({
    'response.created', 'response.in_progress', 'response.queued',
    'response.content_part.added', 'response.content_part.done',
    'response.output_text.done', 'response.refusal.done',
    'response.function_call_arguments.done',
    'keepalive',
    'response.metadata',
})
_KNOWN_PROGRESS_PREFIXES = (
    'response.tool_search_call.', 'response.web_search_call.',
    'response.file_search_call.', 'response.code_interpreter_call.',
    'response.shell_call.', 'response.computer_call.',
    'response.multi_agent_',
)
# Contract bounds (verified by tofu-xtask and mirrored in Rust).
_MAX_RESPONSE_OUTPUT_INDEX = 4095
_MAX_RESPONSE_ITEM_ID_CHARS = 512
_MAX_RESPONSE_TOOL_NAME_CHARS = 512
_UNREPLAYED_REASONING_NOTE = (
    '[Responses] encrypted reasoning not retained: this route does not declare '
    'responses_reasoning_replay, so the request neither asked for it nor can '
    'send it back')


def _retained(item, *, reasoning_replay: bool) -> bool:
    """Whether an output item belongs on the private replay sidecar."""
    return bool(_rust_call("responses_retained_item", {
        "item": item,
        "reasoning_replay": bool(reasoning_replay),
    }))


def _usage_to_openai(usage: object) -> dict:
    """Responses usage → OpenAI Chat Completions usage spelling."""
    return _rust_call("responses_usage_to_openai", {"usage": usage})


def _program_needs_followup(output) -> bool:
    """A program_output without a final message requires another response."""
    return bool(_rust_call("responses_program_needs_followup", {"output": list(output or ())}))


def _multi_agent_message_is_user_visible(item: dict) -> bool:
    """Return whether a Responses message belongs on the user surface."""
    return bool(_rust_call("responses_multi_agent_user_visible", {
        "item": item if isinstance(item, dict) else {},
    }))


class ResponsesSSETranslator:
    """Translate Responses-API SSE events into OpenAI chunk dicts."""

    _RUST_TRANSLATOR_KIND = 'responses'

    def __init__(self, model: str = '', *, reasoning_replay: bool = True,
                 allowed_custom_names=()):
        self.model = model
        self.allowed_custom_names = frozenset(allowed_custom_names)
        self.reasoning_replay = bool(reasoning_replay)
        self._tool_name_reverse: dict = {}
        self._synced_reverse: dict = {}
        self._unreplayed_logged = False
        self._cached_snapshot: dict | None = None
        res = _rust_call("responses_sse_new", {
            "model": str(model or ""),
            "reasoning_replay": self.reasoning_replay,
            "allowed_custom_names": sorted(str(n) for n in self.allowed_custom_names),
        })
        self._handle: int = int(res["handle"])
        self._gen: int = _daemon_generation()

    def __del__(self) -> None:
        handle = getattr(self, "_handle", 0)
        if handle:
            _queue_drop("responses_sse_drop", handle, getattr(self, "_gen", 0))
            self._handle = 0

    @property
    def tool_name_reverse(self) -> dict:
        return self._tool_name_reverse

    @tool_name_reverse.setter
    def tool_name_reverse(self, value: dict) -> None:
        self._tool_name_reverse = value if isinstance(value, dict) else {}
        self._sync_reverse()

    def _sync_reverse(self) -> None:
        if self._tool_name_reverse != self._synced_reverse:
            _rust_call("responses_sse_set_tool_name_reverse", {
                "handle": self._handle,
                "tool_name_reverse": dict(self._tool_name_reverse),
            })
            self._synced_reverse = dict(self._tool_name_reverse)

    def _invalidate_snapshot(self) -> None:
        self._cached_snapshot = None

    def _snapshot(self) -> dict:
        if self._cached_snapshot is None:
            self._cached_snapshot = _rust_call(
                "responses_sse_state_snapshot", {"handle": self._handle}
            )
            if self._cached_snapshot.get("unreplayed_reasoning_noted") and not self._unreplayed_logged:
                self._unreplayed_logged = True
                logger.info(_UNREPLAYED_REASONING_NOTE)
        return self._cached_snapshot

    @property
    def response_items(self) -> list[dict]:
        return self._snapshot().get("response_items", [])

    @property
    def response_id(self) -> str:
        return self._snapshot().get("response_id", "")

    @response_id.setter
    def response_id(self, value: str) -> None:
        self._cached_snapshot = None
        _rust_call("responses_sse_set_response_id", {
            "handle": self._handle,
            "response_id": str(value or ""),
        })

    @property
    def response_output(self) -> list[dict]:
        return self._snapshot().get("response_output", [])

    @property
    def responses_input_usage(self) -> dict | None:
        return self._snapshot().get("responses_input_usage")

    @property
    def unknown_event_types(self) -> set[str]:
        return set(self._snapshot().get("unknown_event_types", ()))

    @property
    def unknown_item_types(self) -> set[str]:
        return set(self._snapshot().get("unknown_item_types", ()))

    def finalized_response_items(self, message: dict) -> list[dict]:
        from lib.llm import responses_replay
        self._sync_reverse()
        return _rust_call("responses_sse_finalized_response_items", {
            "handle": self._handle,
            "message": message if isinstance(message, dict) else {},
            "max_entries": int(responses_replay.MAX_REPLAY_ORDER_ENTRIES),
            "max_text_bytes": int(responses_replay.MAX_REPLAY_MESSAGE_TEXT_BYTES),
        })

    def translate(self, data_str: str) -> list:
        self._sync_reverse()
        self._cached_snapshot = None
        chunks = _rust_call("responses_sse_translate", {
            "handle": self._handle,
            "data_str": str(data_str),
        })
        for item in chunks:
            if isinstance(item, dict) and isinstance(item.get('error'), dict):
                msg = str(item['error'].get('message', ''))
                if msg.startswith('invalid Responses stream: '):
                    logger.warning('[Responses] invalid SSE event: %s', msg[26:226])
        return chunks
