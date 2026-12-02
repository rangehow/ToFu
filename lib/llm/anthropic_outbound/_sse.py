# HOT_PATH
"""Streaming direction: Anthropic SSE events → OpenAI chat.completion chunks (Rust-backed)."""

from lib.llm._rust_bridge import (
    call as _rust_call,
    daemon_generation as _daemon_generation,
    queue_drop as _queue_drop,
)
from lib.llm.anthropic_outbound._from_anthropic import (
    _convert_usage,
    _is_replay_state_block,
    _map_stop_reason,
    _replayable_content_blocks,
    model_refusal_details,
)
from lib.log import get_logger

logger = get_logger(__name__)

_MAX_CONTENT_BLOCK_INDEX = 4095
_MAX_TOOL_USE_ID_CHARS = 512
_MAX_TOOL_NAME_CHARS = 512


class AnthropicSSETranslator:
    """Translate Anthropic SSE event payloads into OpenAI chat.completion chunks."""

    _RUST_TRANSLATOR_KIND = 'anthropic'

    def __init__(self, model: str = ''):
        self.model = model
        self._tool_name_reverse: dict = {}
        self._synced_reverse: dict = {}
        res = _rust_call("anthropic_sse_new", {"model": str(model or "")})
        self._handle: int = int(res["handle"])
        self._gen: int = _daemon_generation()

    def __del__(self) -> None:
        handle = getattr(self, "_handle", 0)
        if handle:
            _queue_drop("anthropic_sse_drop", handle, getattr(self, "_gen", 0))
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
            _rust_call("anthropic_sse_set_tool_name_reverse", {
                "handle": self._handle,
                "tool_name_reverse": dict(self._tool_name_reverse),
            })
            self._synced_reverse = dict(self._tool_name_reverse)

    def tool_call_evidence(self, call_ids: set[str]) -> dict:
        """Metadata from native starts, independent of canonical slot splitting."""
        return _rust_call("anthropic_sse_tool_call_evidence", {
            "handle": self._handle,
            "call_ids": sorted(str(cid) for cid in call_ids),
        })

    @property
    def anthropic_content_blocks(self) -> list[dict]:
        """Complete Anthropic assistant blocks, in original wire order."""
        return _rust_call("anthropic_sse_content_blocks", {"handle": self._handle})

    @property
    def model_refusal(self) -> dict | None:
        st = _rust_call("anthropic_sse_state", {"handle": self._handle})
        return st.get("model_refusal")

    def translate(self, data_str: str) -> list:
        self._sync_reverse()
        chunks = _rust_call("anthropic_sse_translate", {
            "handle": self._handle,
            "data_str": str(data_str),
        })
        for item in chunks:
            if isinstance(item, dict) and isinstance(item.get('error'), dict):
                msg = str(item['error'].get('message', ''))
                if msg.startswith('invalid Anthropic stream: '):
                    logger.warning('[Anthropic] invalid SSE event: %s', msg[26:226])
        return chunks
