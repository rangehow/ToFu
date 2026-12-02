"""lib/llm_sanitize — Message-list sanitization facade backed by `tofu-core-utils`."""

from lib.log import get_logger
from lib.llm_sanitize._fields import (
    _API_MESSAGE_FIELDS,
    _strip_non_api_fields,
    _strip_tool_calls,
)
from lib.llm_sanitize._gateway import (
    _GATEWAY_BLOCKED_TERMS,
    _sanitize_gateway_content,
    _sanitize_messages,
    gateway_blocked_term_sanitize,
)
from lib.llm_sanitize._messages import (
    _drop_empty_assistant_messages,
    _fix_empty_user_messages,
    _merge_consecutive_same_role,
    _strip_empty_text_blocks,
)
from lib.llm_sanitize._toolcalls import (
    _UNNAMED_TOOL_NAME,
    _fix_orphaned_tool_calls,
    _fix_tool_call_adjacency,
    _fix_tool_call_wire_shape,
)

logger = get_logger(__name__)

__all__ = [
    '_GATEWAY_BLOCKED_TERMS',
    '_API_MESSAGE_FIELDS',
    '_sanitize_gateway_content',
    '_sanitize_messages',
    'gateway_blocked_term_sanitize',
    '_strip_non_api_fields',
    '_strip_tool_calls',
    '_fix_orphaned_tool_calls',
    '_fix_tool_call_adjacency',
    '_fix_tool_call_wire_shape',
    '_UNNAMED_TOOL_NAME',
    '_fix_empty_user_messages',
    '_drop_empty_assistant_messages',
    '_merge_consecutive_same_role',
    '_strip_empty_text_blocks',
]
